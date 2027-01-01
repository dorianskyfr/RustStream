//! Adaptive bitrate control (host side).
//!
//! The client already reports, about once per second, how the stream is
//! doing on its side ([`ControlMessage::ClientReport`]): cumulative frames
//! decoded and dropped, and its median decode time. The host combines that
//! with the QUIC round-trip time it measures itself and steers the encoder
//! bitrate with a deliberately cautious policy:
//!
//! * react fast downwards (loss, congestion, a slow decoder): one
//!   multiplicative step of ×[`DOWN_FACTOR`];
//! * climb back slowly (×[`UP_FACTOR`] only after [`UP_STREAK`]
//!   consecutive healthy intervals) and never above the negotiated
//!   ceiling, which stays the session's maximum;
//! * change at most once every [`MIN_CHANGE_INTERVAL`], whichever the
//!   direction, so the target cannot oscillate.
//!
//! The controller is a pure state machine: the caller feeds it samples and
//! the current instant, and it answers with the new target when (and only
//! when) it changes. No I/O, no threads — the policy is unit-tested below.
//!
//! [`ControlMessage::ClientReport`]: ruststream_protocol::ControlMessage::ClientReport

use std::time::{Duration, Instant};

/// Drop ratio on one interval above which the target steps down (5 %).
pub const LOSS_RATIO_THRESHOLD: f64 = 0.05;
/// QUIC round-trip above which the target steps down, in milliseconds.
pub const RTT_THRESHOLD_MS: f64 = 150.0;
/// Multiplicative step down on an unhealthy interval.
pub const DOWN_FACTOR: f64 = 0.7;
/// Multiplicative step up after a full healthy streak.
pub const UP_FACTOR: f64 = 1.15;
/// Consecutive healthy intervals required before stepping back up.
pub const UP_STREAK: u32 = 5;
/// Minimum delay between two target changes, in either direction.
pub const MIN_CHANGE_INTERVAL: Duration = Duration::from_secs(2);
/// The target never goes below this absolute bitrate…
pub const ABSOLUTE_FLOOR_KBPS: u32 = 500;
/// …nor below this percentage of the negotiated ceiling.
pub const FLOOR_PERCENT: u32 = 15;
/// A per-interval counter delta above this is not a measurement but a
/// counter reset: reports arrive about once per second and a session runs
/// at most a few hundred frames per second, so a million-frame delta can
/// only mean the client's counters restarted. The interval is then used
/// as the new baseline instead of feeding garbage into the policy.
pub const MAX_PLAUSIBLE_DELTA: u32 = 1_000_000;

/// One client report, as consumed by the controller. The counters are the
/// client's cumulative counters; the controller derives the per-interval
/// deltas itself.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClientSample {
    pub frames_decoded: u32,
    pub frames_dropped: u32,
    /// Client-side median decode time on the interval, in microseconds.
    pub decode_us_p50: u32,
    /// QUIC round-trip measured by the host, in milliseconds.
    pub rtt_ms: f64,
}

/// Why the target changed. Logged by the host on every change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdaptReason {
    /// Too many frames dropped on the interval.
    Loss,
    /// Round-trip time above [`RTT_THRESHOLD_MS`].
    Rtt,
    /// The client decodes slower than one frame interval.
    SlowDecode,
    /// Sustained healthy intervals: cautious step back up.
    Recovery,
}

/// A target change decided by the controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdaptEvent {
    pub target_kbps: u32,
    pub reason: AdaptReason,
}

/// Stateful bitrate controller for one session. The negotiated bitrate is
/// the ceiling and the starting target.
#[derive(Debug)]
pub struct BitrateController {
    ceiling_kbps: u32,
    floor_kbps: u32,
    target_kbps: u32,
    fps: u32,
    /// Last cumulative counters seen (decoded, dropped).
    prev: Option<(u32, u32)>,
    healthy_streak: u32,
    last_change: Option<Instant>,
}

impl BitrateController {
    pub fn new(ceiling_kbps: u32, fps: u32) -> Self {
        let ceiling = ceiling_kbps.max(1);
        // Floor: the larger of the absolute floor and the ceiling
        // fraction, but never above the ceiling itself (a session
        // negotiated under the absolute floor simply cannot adapt down).
        let floor = ABSOLUTE_FLOOR_KBPS
            .max(ceiling * FLOOR_PERCENT / 100)
            .min(ceiling);
        Self {
            ceiling_kbps: ceiling,
            floor_kbps: floor,
            target_kbps: ceiling,
            fps: fps.max(1),
            prev: None,
            healthy_streak: 0,
            last_change: None,
        }
    }

    /// The bitrate the encoder should currently run at.
    pub fn target_kbps(&self) -> u32 {
        self.target_kbps
    }

    pub fn ceiling_kbps(&self) -> u32 {
        self.ceiling_kbps
    }

    pub fn floor_kbps(&self) -> u32 {
        self.floor_kbps
    }

    /// Per-frame time budget for the client's decoder, in microseconds:
    /// decoding slower than this cannot sustain the frame rate.
    fn decode_budget_us(&self) -> u32 {
        1_000_000 / self.fps
    }

    fn cooled_down(&self, now: Instant) -> bool {
        self.last_change
            .is_none_or(|t| now.duration_since(t) >= MIN_CHANGE_INTERVAL)
    }

    /// Feeds one client report. Returns the change to apply, if any.
    pub fn observe(&mut self, sample: ClientSample, now: Instant) -> Option<AdaptEvent> {
        let current = (sample.frames_decoded, sample.frames_dropped);
        // The baseline is refreshed on every call, whatever happens next,
        // so a skipped interval never distorts the following delta.
        let prev = self.prev.replace(current)?;
        // Wrapping subtraction: the client's counters are u32 and may
        // wrap during a long session; a wrap is a small, correct delta.
        let decoded = sample.frames_decoded.wrapping_sub(prev.0);
        let dropped = sample.frames_dropped.wrapping_sub(prev.1);
        if decoded > MAX_PLAUSIBLE_DELTA || dropped > MAX_PLAUSIBLE_DELTA {
            // Counter reset, not a measurement (see MAX_PLAUSIBLE_DELTA):
            // the new baseline is already stored; wait for the next one.
            return None;
        }
        let total = u64::from(decoded) + u64::from(dropped);
        if total == 0 {
            // Nothing flowed on this interval (static screen): no evidence
            // either way. The healthy streak is left untouched — an idle
            // desktop is neither proof of health nor of congestion.
            return None;
        }
        let loss_ratio = dropped as f64 / total as f64;
        // Priority order when several signals are bad at once: the one
        // that most directly wastes the stream first.
        let bad = if loss_ratio > LOSS_RATIO_THRESHOLD {
            Some(AdaptReason::Loss)
        } else if sample.rtt_ms > RTT_THRESHOLD_MS {
            Some(AdaptReason::Rtt)
        } else if sample.decode_us_p50 > self.decode_budget_us() {
            Some(AdaptReason::SlowDecode)
        } else {
            None
        };
        match bad {
            Some(reason) => {
                self.healthy_streak = 0;
                if !self.cooled_down(now) || self.target_kbps <= self.floor_kbps {
                    return None;
                }
                let next = (f64::from(self.target_kbps) * DOWN_FACTOR).round() as u32;
                let next = next.clamp(self.floor_kbps, self.ceiling_kbps);
                if next >= self.target_kbps {
                    return None;
                }
                self.target_kbps = next;
                self.last_change = Some(now);
                Some(AdaptEvent {
                    target_kbps: next,
                    reason,
                })
            }
            None => {
                self.healthy_streak = self.healthy_streak.saturating_add(1);
                if self.healthy_streak < UP_STREAK
                    || self.target_kbps >= self.ceiling_kbps
                    || !self.cooled_down(now)
                {
                    // The streak is *not* reset when only the cooldown is
                    // missing: the next healthy interval after the
                    // cooldown may step up immediately.
                    return None;
                }
                let next = (f64::from(self.target_kbps) * UP_FACTOR).round() as u32;
                let next = next.min(self.ceiling_kbps);
                if next <= self.target_kbps {
                    return None;
                }
                self.target_kbps = next;
                self.healthy_streak = 0;
                self.last_change = Some(now);
                Some(AdaptEvent {
                    target_kbps: next,
                    reason: AdaptReason::Recovery,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy(decoded: u32, dropped: u32) -> ClientSample {
        ClientSample {
            frames_decoded: decoded,
            frames_dropped: dropped,
            decode_us_p50: 4_000,
            rtt_ms: 5.0,
        }
    }

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    /// Steps the controller down once (20 000 → 14 000) and returns the
    /// baseline instant and the counters reached so far.
    fn stepped_down() -> (BitrateController, Instant, u32) {
        let base = Instant::now();
        let mut c = BitrateController::new(20_000, 60);
        assert!(c.observe(healthy(1_000, 0), at(base, 0)).is_none());
        let ev = c
            .observe(healthy(1_900, 100), at(base, 1))
            .expect("loss steps down");
        assert_eq!(
            ev,
            AdaptEvent {
                target_kbps: 14_000,
                reason: AdaptReason::Loss
            }
        );
        (c, base, 2_000)
    }

    #[test]
    fn starts_at_ceiling_and_floor_bounds() {
        let c = BitrateController::new(20_000, 60);
        assert_eq!(c.target_kbps(), 20_000);
        assert_eq!(c.ceiling_kbps(), 20_000);
        // max(500, 15 % of 20 000) = 3 000.
        assert_eq!(c.floor_kbps(), 3_000);
        // max(500, 15 % of 1 000) = 500.
        assert_eq!(BitrateController::new(1_000, 60).floor_kbps(), 500);
        // A ceiling under the absolute floor cannot adapt down at all.
        let c = BitrateController::new(400, 60);
        assert_eq!(c.floor_kbps(), 400);
        assert_eq!(c.target_kbps(), 400);
    }

    #[test]
    fn first_report_only_sets_the_baseline() {
        let base = Instant::now();
        let mut c = BitrateController::new(20_000, 60);
        // Even catastrophic cumulative counters say nothing without a
        // previous sample to diff against.
        let terrible = ClientSample {
            frames_decoded: 10,
            frames_dropped: 9_999,
            decode_us_p50: 999_999,
            rtt_ms: 9_999.0,
        };
        assert!(c.observe(terrible, at(base, 0)).is_none());
        assert_eq!(c.target_kbps(), 20_000);
    }

    #[test]
    fn loss_steps_down() {
        let (c, _, _) = stepped_down();
        assert_eq!(c.target_kbps(), 14_000);
    }

    #[test]
    fn rtt_steps_down() {
        let base = Instant::now();
        let mut c = BitrateController::new(20_000, 60);
        assert!(c.observe(healthy(1_000, 0), at(base, 0)).is_none());
        let mut s = healthy(1_060, 0);
        s.rtt_ms = 200.0;
        let ev = c.observe(s, at(base, 1)).expect("high RTT steps down");
        assert_eq!(ev.target_kbps, 14_000);
        assert_eq!(ev.reason, AdaptReason::Rtt);
    }

    #[test]
    fn slow_decode_steps_down() {
        let base = Instant::now();
        let mut c = BitrateController::new(20_000, 60);
        assert!(c.observe(healthy(1_000, 0), at(base, 0)).is_none());
        // At 60 fps the frame budget is 16 666 µs; 20 ms decode is over.
        let mut s = healthy(1_060, 0);
        s.decode_us_p50 = 20_000;
        let ev = c.observe(s, at(base, 1)).expect("slow decode steps down");
        assert_eq!(ev.target_kbps, 14_000);
        assert_eq!(ev.reason, AdaptReason::SlowDecode);
        // Exactly at budget is still healthy: no event, streak grows.
        let mut c = BitrateController::new(20_000, 60);
        assert!(c.observe(healthy(1_000, 0), at(base, 0)).is_none());
        let mut s = healthy(1_060, 0);
        s.decode_us_p50 = 16_666;
        assert!(c.observe(s, at(base, 1)).is_none());
        assert_eq!(c.target_kbps(), 20_000);
    }

    #[test]
    fn cooldown_blocks_a_second_change() {
        let (mut c, base, _) = stepped_down(); // changed at base+1, counters (1_900, 100)
        // One second later: still bad (+1 000 decoded, +100 dropped), but
        // the cooldown forbids a change.
        assert!(c.observe(healthy(2_900, 200), at(base, 2)).is_none());
        assert_eq!(c.target_kbps(), 14_000);
        // After the cooldown the next bad interval steps down again.
        let ev = c
            .observe(healthy(3_800, 300), at(base, 4))
            .expect("post-cooldown step down");
        assert_eq!(ev.target_kbps, 9_800);
    }

    #[test]
    fn recovery_needs_five_healthy_intervals_and_is_capped() {
        let (mut c, base, mut n) = stepped_down(); // 14 000, changed at base+1
        // Four healthy intervals are not enough.
        for i in 0..4 {
            n += 60;
            assert!(
                c.observe(healthy(n, 100), at(base, 2 + i)).is_none(),
                "healthy interval {i} must not step up yet"
            );
        }
        // The fifth steps up by ×1.15.
        n += 60;
        let ev = c
            .observe(healthy(n, 100), at(base, 6))
            .expect("fifth healthy interval steps up");
        assert_eq!(
            ev,
            AdaptEvent {
                target_kbps: 16_100,
                reason: AdaptReason::Recovery
            }
        );
        // Further streaks climb but never past the negotiated ceiling.
        let mut t = 6;
        let mut last = 16_100;
        for _ in 0..4 {
            for _ in 0..UP_STREAK {
                t += 1;
                n += 60;
                if let Some(ev) = c.observe(healthy(n, 100), at(base, t)) {
                    assert!(ev.target_kbps > last, "steps up only");
                    assert!(ev.target_kbps <= 20_000, "never above the ceiling");
                    last = ev.target_kbps;
                }
            }
        }
        assert_eq!(c.target_kbps(), 20_000);
        // At the ceiling, healthy intervals stay quiet.
        t += 1;
        n += 60;
        assert!(c.observe(healthy(n, 100), at(base, t)).is_none());
    }

    #[test]
    fn floor_is_never_crossed() {
        let base = Instant::now();
        let mut c = BitrateController::new(2_000, 60); // floor = 500
        assert!(c.observe(healthy(1_000, 0), at(base, 0)).is_none());
        let mut n = 1_000;
        let mut d = 0;
        let mut t = 0;
        // Bad intervals spaced past the cooldown: 2000 → 1400 → 980 →
        // 686 → 500 (clamped), then no further change.
        for expected in [1_400, 980, 686, 500] {
            t += 3;
            n += 100;
            d += 100;
            let ev = c
                .observe(healthy(n, d), at(base, t))
                .expect("step down above the floor");
            assert_eq!(ev.target_kbps, expected);
        }
        assert_eq!(c.target_kbps(), c.floor_kbps());
        t += 3;
        n += 100;
        d += 100;
        assert!(c.observe(healthy(n, d), at(base, t)).is_none());
        assert_eq!(c.target_kbps(), 500);
    }

    #[test]
    fn alternating_reports_do_not_oscillate() {
        let base = Instant::now();
        let mut c = BitrateController::new(20_000, 60);
        assert!(c.observe(healthy(1_000, 0), at(base, 0)).is_none());
        let mut n = 1_000;
        let mut d = 0;
        let mut t = 0;
        let mut last_target = 20_000;
        let mut changes = 0;
        // Alternate one bad and one healthy interval, all spaced past the
        // cooldown: the target may only ever go down (a single healthy
        // interval never builds the streak needed to climb back).
        for _ in 0..5 {
            t += 3;
            n += 100;
            d += 100;
            if let Some(ev) = c.observe(healthy(n, d), at(base, t)) {
                assert_eq!(ev.reason, AdaptReason::Loss);
                assert!(ev.target_kbps < last_target);
                last_target = ev.target_kbps;
                changes += 1;
            }
            t += 3;
            n += 60;
            assert!(
                c.observe(healthy(n, d), at(base, t)).is_none(),
                "a lone healthy interval must never step up"
            );
        }
        assert_eq!(changes, 5);
        assert_eq!(c.target_kbps(), last_target);
    }

    #[test]
    fn counter_wraparound_is_a_normal_delta() {
        let base = Instant::now();
        let mut c = BitrateController::new(20_000, 60);
        // Baseline just before the u32 wrap.
        assert!(c.observe(healthy(u32::MAX - 4, 0), at(base, 0)).is_none());
        // 20 more decoded frames across the wrap: a healthy interval.
        assert!(c.observe(healthy(15, 0), at(base, 1)).is_none());
        // A bad interval computed across the same arithmetic still fires:
        // +60 decoded, +30 dropped → 33 % loss.
        let ev = c
            .observe(healthy(75, 30), at(base, 2))
            .expect("loss across the wrap still steps down");
        assert_eq!(ev.reason, AdaptReason::Loss);
        assert_eq!(ev.target_kbps, 14_000);
    }

    #[test]
    fn counter_reset_rebaselines() {
        let base = Instant::now();
        let mut c = BitrateController::new(20_000, 60);
        assert!(c.observe(healthy(5_000, 100), at(base, 0)).is_none());
        // Counters restarted near zero: the wrapping delta is enormous,
        // which the controller treats as a reset, not as a catastrophe.
        assert!(c.observe(healthy(10, 0), at(base, 1)).is_none());
        assert_eq!(c.target_kbps(), 20_000);
        // The following interval is measured against the new baseline:
        // +60 decoded, +40 dropped → 40 % loss → step down.
        let ev = c
            .observe(healthy(70, 40), at(base, 2))
            .expect("post-reset interval is measured normally");
        assert_eq!(ev.reason, AdaptReason::Loss);
    }

    #[test]
    fn empty_interval_is_neutral() {
        let (mut c, base, n) = stepped_down(); // streak reset, at 14 000
        // Four healthy intervals.
        let mut m = n;
        for i in 0..4 {
            m += 60;
            assert!(c.observe(healthy(m, 100), at(base, 2 + i)).is_none());
        }
        // An interval with no frames at all must not reset the streak…
        assert!(c.observe(healthy(m, 100), at(base, 6)).is_none());
        // …so the next healthy interval is the fifth and steps up.
        m += 60;
        let ev = c
            .observe(healthy(m, 100), at(base, 7))
            .expect("fifth healthy interval after an empty one steps up");
        assert_eq!(ev.reason, AdaptReason::Recovery);
        assert_eq!(ev.target_kbps, 16_100);
    }

    #[test]
    fn healthy_at_ceiling_is_quiet() {
        let base = Instant::now();
        let mut c = BitrateController::new(20_000, 60);
        assert!(c.observe(healthy(0, 0), at(base, 0)).is_none());
        let mut n = 0;
        for i in 1..=10 {
            n += 60;
            assert!(c.observe(healthy(n, 0), at(base, i)).is_none());
        }
        assert_eq!(c.target_kbps(), 20_000);
    }
}

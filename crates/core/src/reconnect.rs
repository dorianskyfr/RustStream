//! Automatic-reconnection policy (phase 5, part B) — pure logic.
//!
//! When an established session dies from a network loss, the client
//! retries on its own for a bounded window instead of giving the user a
//! dead screen. This module decides *when*: the async supervisor in
//! [`crate::client`] only executes the decisions, so the whole policy is
//! unit-testable with a fake timeline and a fixed jitter seed.
//!
//! Rules:
//! * Exponential backoff: 1 s, 2 s, 4 s, 8 s, 16 s, then capped at
//!   30 s, each delay jittered by ±20 % so two clients of the same host
//!   (or a fleet behind one NAT) do not retry in lockstep.
//! * Total budget: attempts stop once the outage has lasted
//!   [`TOTAL_WINDOW`] (5 minutes). A network that is still down after
//!   five minutes is a human problem, not a retry problem.
//! * A session that stayed up at least [`STABLE_SESSION`] (60 s) resets
//!   the outage completely: the next loss starts again at attempt 1
//!   with a fresh window. Short-lived sessions do *not* reset — a
//!   flapping link must not earn itself infinite retries.

use std::time::{Duration, Instant};

/// Delay before the first reconnection attempt.
pub const BASE_DELAY: Duration = Duration::from_secs(1);
/// Upper bound of one backoff delay (before jitter).
pub const MAX_DELAY: Duration = Duration::from_secs(30);
/// Total outage duration after which the client gives up.
pub const TOTAL_WINDOW: Duration = Duration::from_secs(300);
/// A session at least this long proves the path healthy and resets
/// the outage bookkeeping.
pub const STABLE_SESSION: Duration = Duration::from_secs(60);

/// Backoff base for `attempt` (1-based), before jitter:
/// 1 s, 2 s, 4 s, 8 s, 16 s, then capped at [`MAX_DELAY`].
pub fn base_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(5);
    let scaled = BASE_DELAY.saturating_mul(1 << shift);
    if scaled > MAX_DELAY {
        MAX_DELAY
    } else {
        scaled
    }
}

/// Creates a tracker with a caller-supplied jitter seed (OS randomness
/// in production, a fixed value in tests — the sequence is fully
/// deterministic for a given seed).
#[derive(Debug)]
pub struct ReconnectTracker {
    jitter_state: u64,
    outage_start: Option<Instant>,
    attempts: u32,
}

impl ReconnectTracker {
    pub fn new(seed: u64) -> Self {
        Self {
            // xorshift degenerates on a zero state; remap it.
            jitter_state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
            outage_start: None,
            attempts: 0,
        }
    }

    /// Records the end of a session (or of a failed attempt) at `now`.
    /// `established_for` is how long the session had been connected,
    /// `None` if it never got established. A stable session resets the
    /// outage; in every case the outage clock starts at the first loss
    /// that has not been reset since.
    pub fn note_session_end(&mut self, now: Instant, established_for: Option<Duration>) {
        if let Some(d) = established_for
            && d >= STABLE_SESSION
        {
            self.attempts = 0;
            self.outage_start = None;
        }
        if self.outage_start.is_none() {
            self.outage_start = Some(now);
        }
    }

    /// Decides the next attempt: `Some((attempt_number, delay))`, or
    /// `None` when the outage has already lasted [`TOTAL_WINDOW`] and
    /// the client must give up. Attempt numbers are 1-based and keep
    /// increasing across short-lived sessions within one outage.
    pub fn next_attempt(&mut self, now: Instant) -> Option<(u32, Duration)> {
        let start = self.outage_start?;
        if now.duration_since(start) >= TOTAL_WINDOW {
            return None;
        }
        self.attempts += 1;
        let delay = jittered(base_delay(self.attempts), &mut self.jitter_state);
        Some((self.attempts, delay))
    }

    /// Attempts granted so far in the current outage.
    pub fn attempts(&self) -> u32 {
        self.attempts
    }
}

/// xorshift64* — tiny, deterministic, good enough for jitter (this is
/// not a cryptographic use; unpredictability is not required, only
/// decorrelation between clients and between attempts).
fn next_rand(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *state = x;
    x.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

/// Applies ±20 % jitter: the result lies in `[0.8 × base, 1.2 × base)`.
fn jittered(base: Duration, state: &mut u64) -> Duration {
    let permille = 800 + next_rand(state) % 400;
    let ms = base.as_millis() as u64 * permille / 1000;
    Duration::from_millis(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Instant {
        Instant::now()
    }

    /// The unjittered bases the delays must stay within ±20 % of.
    const BASES: [u64; 8] = [1, 2, 4, 8, 16, 30, 30, 30];

    #[test]
    fn delays_grow_to_the_cap_with_bounded_jitter() {
        let start = t0();
        let mut tr = ReconnectTracker::new(42);
        tr.note_session_end(start, Some(Duration::from_secs(5)));
        for (i, base_s) in BASES.iter().enumerate() {
            let (attempt, delay) = tr
                .next_attempt(start + Duration::from_secs(i as u64))
                .expect("within window");
            assert_eq!(attempt, i as u32 + 1);
            let base = Duration::from_secs(*base_s);
            assert!(
                delay >= base.mul_f64(0.8) && delay < base.mul_f64(1.2),
                "attempt {attempt}: delay {delay:?} outside ±20% of {base:?}"
            );
        }
    }

    #[test]
    fn jitter_is_deterministic_per_seed_and_differs_across_seeds() {
        let start = t0();
        let seq = |seed: u64| {
            let mut tr = ReconnectTracker::new(seed);
            tr.note_session_end(start, None);
            (0..6)
                .map(|i| {
                    tr.next_attempt(start + Duration::from_secs(i))
                        .expect("attempt")
                        .1
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(seq(7), seq(7), "same seed, same sequence");
        assert_ne!(seq(7), seq(8), "different seeds decorrelate");
        // A zero seed must not degenerate into a constant sequence.
        let zero = seq(0);
        assert!(zero.windows(2).any(|w| w[0] != w[1]));
    }

    #[test]
    fn gives_up_after_the_total_window() {
        let start = t0();
        let mut tr = ReconnectTracker::new(1);
        tr.note_session_end(start, Some(Duration::from_secs(3)));
        // Just inside the window: still granted.
        assert!(
            tr.next_attempt(start + TOTAL_WINDOW - Duration::from_secs(1))
                .is_some()
        );
        // At the window boundary: over.
        assert!(tr.next_attempt(start + TOTAL_WINDOW).is_none());
        assert!(tr.next_attempt(start + TOTAL_WINDOW * 2).is_none());
    }

    #[test]
    fn stable_session_resets_attempts_and_window() {
        let start = t0();
        let mut tr = ReconnectTracker::new(3);
        tr.note_session_end(start, Some(Duration::from_secs(2)));
        assert_eq!(tr.next_attempt(start).expect("1").0, 1);
        assert_eq!(tr.next_attempt(start).expect("2").0, 2);
        // A session that then stays up 61 s resets everything: the next
        // loss is a brand-new outage even long after the first one.
        let later = start + Duration::from_secs(400);
        tr.note_session_end(later, Some(Duration::from_secs(61)));
        let (attempt, delay) = tr.next_attempt(later).expect("fresh window");
        assert_eq!(attempt, 1);
        assert!(delay < BASE_DELAY.mul_f64(1.2));
        assert_eq!(tr.attempts(), 1);
    }

    #[test]
    fn short_session_does_not_reset() {
        let start = t0();
        let mut tr = ReconnectTracker::new(3);
        tr.note_session_end(start, Some(Duration::from_secs(2)));
        assert_eq!(tr.next_attempt(start).expect("1").0, 1);
        // Reconnected, but dropped again after 10 s: same outage, the
        // backoff keeps growing and the window keeps running from the
        // first loss.
        let t1 = start + Duration::from_secs(30);
        tr.note_session_end(t1, Some(Duration::from_secs(10)));
        assert_eq!(tr.next_attempt(t1).expect("2").0, 2);
        assert!(tr.next_attempt(start + TOTAL_WINDOW).is_none());
    }

    #[test]
    fn unestablished_attempts_count_toward_the_window() {
        let start = t0();
        let mut tr = ReconnectTracker::new(9);
        // A failed attempt never established a session: no reset, and
        // the outage clock started at the first recorded end.
        tr.note_session_end(start, None);
        assert_eq!(tr.next_attempt(start).expect("1").0, 1);
        tr.note_session_end(start + Duration::from_secs(20), None);
        assert_eq!(
            tr.next_attempt(start + Duration::from_secs(20))
                .expect("2")
                .0,
            2
        );
    }
}

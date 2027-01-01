//! NTP-style estimation of the offset between the client's and the
//! host's monotonic clocks.
//!
//! Each exchange gives four timestamps (µs, each on its own clock):
//!
//! ```text
//! client t0 ── TimeSyncRequest ──▶ host t1 (receive)
//! client t3 ◀─ TimeSyncResponse ── host t2 (send)
//! ```
//!
//! From one exchange: `rtt = (t3 − t0) − (t2 − t1)` (the host's
//! processing time is excluded) and
//! `offset = ((t1 − t0) + (t2 − t3)) / 2`, the value to *add* to a host
//! monotonic timestamp to express it on the client's monotonic clock.
//! A single exchange is noisy (asymmetric queuing biases the offset by
//! up to half the RTT), so the estimator keeps a small window of recent
//! exchanges, rejects outliers, and reports the median offset of the
//! lowest-RTT samples.
//!
//! The result is an **estimate**: the two clocks drift independently
//! and nothing here corrects that drift between sync bursts. It backs
//! the *estimated* display latency (`estimated_display_latency`), and
//! must never be presented as an exact measurement.

use std::collections::VecDeque;

/// Samples kept for the estimate.
const MAX_SAMPLES: usize = 16;
/// A new sample whose RTT exceeds `3 ×` the best RTT seen so far by
/// more than this margin (µs) is an outlier (a scheduling or network
/// hiccup) and is rejected: its offset would be biased by the spike.
const OUTLIER_MARGIN_US: i128 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sample {
    rtt_us: u64,
    offset_us: i64,
}

/// The current best estimate of the clock offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockEstimate {
    /// Add this to a host monotonic timestamp (µs) to express it on the
    /// client's monotonic clock. May be negative.
    pub offset_us: i64,
    /// Round-trip time of the best exchange used, in µs. The offset
    /// error is bounded by roughly half of this.
    pub rtt_us: u64,
    /// Number of samples the estimate rests on.
    pub samples: usize,
}

/// Stateful estimator: feed it every completed exchange with
/// [`ClockSync::observe`]; it returns the updated estimate when the
/// exchange was accepted.
#[derive(Debug, Default)]
pub struct ClockSync {
    samples: VecDeque<Sample>,
}

impl ClockSync {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one exchange. `client_send_us`/`client_recv_us` are on
    /// the client's monotonic clock, `host_recv_us`/`host_send_us` on
    /// the host's. Returns the current estimate, or `None` when the
    /// exchange was rejected (impossible RTT or outlier).
    pub fn observe(
        &mut self,
        client_send_us: u64,
        host_recv_us: u64,
        host_send_us: u64,
        client_recv_us: u64,
    ) -> Option<ClockEstimate> {
        let (t0, t1, t2, t3) = (
            i128::from(client_send_us),
            i128::from(host_recv_us),
            i128::from(host_send_us),
            i128::from(client_recv_us),
        );
        let rtt = (t3 - t0) - (t2 - t1);
        if rtt < 0 || t2 < t1 {
            return None;
        }
        let offset = ((t1 - t0) + (t2 - t3)) / 2;
        let sample = Sample {
            rtt_us: u64::try_from(rtt).unwrap_or(u64::MAX),
            offset_us: i64::try_from(offset).unwrap_or(i64::MAX),
        };
        if let Some(best) = self.samples.iter().map(|s| s.rtt_us).min()
            && i128::from(sample.rtt_us) > 3 * i128::from(best) + OUTLIER_MARGIN_US
        {
            return None;
        }
        self.samples.push_back(sample);
        if self.samples.len() > MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.estimate()
    }

    /// The current estimate, or `None` before the first accepted
    /// exchange.
    pub fn estimate(&self) -> Option<ClockEstimate> {
        let best_rtt = self.samples.iter().map(|s| s.rtt_us).min()?;
        // Only the sharpest exchanges vote: their queuing asymmetry —
        // the dominant error source — is the smallest.
        let cutoff = best_rtt + best_rtt / 2 + 1_000;
        let mut offsets: Vec<i64> = self
            .samples
            .iter()
            .filter(|s| s.rtt_us <= cutoff)
            .map(|s| s.offset_us)
            .collect();
        offsets.sort_unstable();
        let offset_us = offsets[offsets.len() / 2];
        Some(ClockEstimate {
            offset_us,
            rtt_us: best_rtt,
            samples: offsets.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One synthetic exchange: host clock = client clock + `offset`,
    /// `up`/`down` one-way delays, `proc` host processing time.
    fn exchange(
        sync: &mut ClockSync,
        t0: u64,
        offset: i64,
        up: u64,
        down: u64,
        proc: u64,
    ) -> Option<ClockEstimate> {
        let host = |client_us: u64| (i128::from(client_us) + i128::from(offset)) as u64;
        let t1 = host(t0 + up);
        let t2 = host(t0 + up + proc);
        let t3 = t0 + up + proc + down;
        sync.observe(t0, t1, t2, t3)
    }

    #[test]
    fn recovers_a_positive_offset() {
        let mut sync = ClockSync::new();
        // Symmetric 5 ms delays: the estimate must be exact.
        let est = exchange(&mut sync, 1_000_000, 250_000, 5_000, 5_000, 100).expect("accepted");
        assert_eq!(est.offset_us, 250_000);
        assert_eq!(est.rtt_us, 10_000);
        assert_eq!(est.samples, 1);
    }

    #[test]
    fn recovers_a_negative_offset() {
        let mut sync = ClockSync::new();
        let est = exchange(&mut sync, 5_000_000, -120_000, 2_000, 2_000, 50).expect("accepted");
        assert_eq!(est.offset_us, -120_000);
    }

    #[test]
    fn host_processing_time_is_not_counted_as_rtt() {
        let mut sync = ClockSync::new();
        // A slow host (50 ms between receive and send) must not inflate
        // the measured RTT nor bias the offset.
        let est = exchange(&mut sync, 0, 42_000, 3_000, 3_000, 50_000).expect("accepted");
        assert_eq!(est.rtt_us, 6_000);
        assert_eq!(est.offset_us, 42_000);
    }

    #[test]
    fn median_of_burst_smooths_jitter() {
        let mut sync = ClockSync::new();
        // Asymmetric jitter biases each sample by (up − down) / 2; the
        // median of the burst stays within that jitter of the truth.
        let delays = [
            (4_000, 6_000),
            (5_000, 5_000),
            (6_000, 4_000),
            (5_500, 4_500),
        ];
        let mut est = None;
        for (i, (up, down)) in delays.iter().enumerate() {
            est = exchange(
                &mut sync,
                1_000_000 + i as u64 * 200_000,
                80_000,
                *up,
                *down,
                80,
            );
        }
        let est = est.expect("accepted");
        assert!(
            (est.offset_us - 80_000).abs() <= 1_000,
            "offset {}",
            est.offset_us
        );
        assert_eq!(est.samples, 4);
    }

    #[test]
    fn outlier_exchange_is_rejected() {
        let mut sync = ClockSync::new();
        for i in 0..3 {
            exchange(&mut sync, i * 200_000, 10_000, 1_000, 1_000, 10);
        }
        let before = sync.estimate().expect("estimate");
        // One exchange stalls 500 ms on the way up: rejected outright.
        let rejected = exchange(&mut sync, 1_000_000, 10_000, 500_000, 1_000, 10);
        assert!(rejected.is_none());
        assert_eq!(sync.estimate(), Some(before));
    }

    #[test]
    fn impossible_exchanges_are_rejected() {
        let mut sync = ClockSync::new();
        // Host send before host receive.
        assert!(sync.observe(0, 5_000, 4_000, 10_000).is_none());
        // Negative RTT: host processing longer than the whole exchange.
        assert!(sync.observe(0, 1_000, 900_000, 10_000).is_none());
        assert!(sync.estimate().is_none());
    }
}

//! Receiver-side jitter buffer for audio frames.
//!
//! Audio frames arrive over unreliable datagrams: they can be lost,
//! duplicated or reordered. Playback needs one frame every 20 ms, in
//! `seq` order. This buffer holds up to `capacity` frames (default 10
//! = 200 ms) to absorb reordering, drops what arrives too late to be
//! played, and tells the consumer exactly when a gap must be concealed
//! (PLC) instead of played.
//!
//! Sequence numbers are `u32` and wrap; all comparisons use wrapping
//! distances from the next expected sequence number, so a session
//! crossing the wrap plays through without a glitch.

/// Default capacity: 10 frames = 200 ms of audio.
pub const DEFAULT_CAPACITY: usize = 10;

/// Counters describing what the buffer has seen. All start at zero.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JitterStats {
    /// Packets accepted into the buffer.
    pub received: u64,
    /// Frames handed to the consumer for playback.
    pub played: u64,
    /// Frames declared lost (concealed gaps + capacity evictions).
    pub lost: u64,
    /// Packets dropped because their turn had already passed.
    pub late: u64,
    /// Packets dropped because the same `seq` was already buffered.
    pub duplicates: u64,
}

/// Outcome of [`JitterBuffer::push`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    /// The packet is buffered (possibly after evicting older frames).
    Queued,
    /// The packet's turn had already passed; dropped.
    Late,
    /// The same `seq` was already buffered; dropped.
    Duplicate,
}

/// Outcome of [`JitterBuffer::pop`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pop {
    /// The next frame, in sequence.
    Frame(Vec<u8>),
    /// The next frame never arrived (or was evicted) but later frames
    /// are waiting: the consumer must conceal one frame (PLC) now.
    Conceal,
    /// Nothing to play and no later frame waiting: the consumer
    /// should output silence (or wait) without advancing the sequence.
    Empty,
}

/// A bounded, sequence-ordered buffer of Opus packets.
#[derive(Debug)]
pub struct JitterBuffer {
    capacity: usize,
    /// Next sequence number to hand out; `None` until the first push.
    next: Option<u32>,
    /// Buffered packets, kept sorted by wrapping distance from `next`.
    queue: Vec<(u32, Vec<u8>)>,
    stats: JitterStats,
}

impl JitterBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            next: None,
            queue: Vec::new(),
            stats: JitterStats::default(),
        }
    }

    pub fn stats(&self) -> JitterStats {
        self.stats
    }

    /// Number of packets currently buffered.
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Wrapping distance of `seq` ahead of the next expected number
    /// (negative when `seq` is already in the past).
    fn distance(&self, seq: u32) -> i32 {
        match self.next {
            Some(next) => seq.wrapping_sub(next) as i32,
            None => 0,
        }
    }

    /// Offers one received packet to the buffer. The first packet
    /// received anchors the sequence: anything earlier than it is
    /// late by definition (at session start this can drop a frame or
    /// two that were reordered ahead of it — inaudible, and preferable
    /// to waiting indefinitely for a frame that may never come).
    pub fn push(&mut self, seq: u32, payload: Vec<u8>) -> PushOutcome {
        if self.next.is_none() {
            self.next = Some(seq);
        }
        if self.distance(seq) < 0 {
            self.stats.late += 1;
            return PushOutcome::Late;
        }
        if self.queue.iter().any(|&(s, _)| s == seq) {
            self.stats.duplicates += 1;
            return PushOutcome::Duplicate;
        }
        let dist = self.distance(seq);
        let at = self
            .queue
            .iter()
            .position(|&(s, _)| self.distance(s) > dist)
            .unwrap_or(self.queue.len());
        self.queue.insert(at, (seq, payload));
        self.stats.received += 1;
        // Over capacity: evict from the front (the oldest frames).
        // Evicting the expected frame declares it lost and advances.
        while self.queue.len() > self.capacity {
            let (evicted, _) = self.queue.remove(0);
            if Some(evicted) == self.next {
                self.stats.lost += 1;
                self.next = Some(evicted.wrapping_add(1));
            }
        }
        PushOutcome::Queued
    }

    /// Takes the next frame to play, in sequence.
    pub fn pop(&mut self) -> Pop {
        let Some(next) = self.next else {
            return Pop::Empty;
        };
        if self.queue.first().is_some_and(|&(s, _)| s == next) {
            let (_, payload) = self.queue.remove(0);
            self.next = Some(next.wrapping_add(1));
            self.stats.played += 1;
            return Pop::Frame(payload);
        }
        if self.queue.is_empty() {
            return Pop::Empty;
        }
        // A later frame is waiting but the expected one is missing:
        // declare it lost and let the consumer conceal it.
        self.stats.lost += 1;
        self.next = Some(next.wrapping_add(1));
        Pop::Conceal
    }
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_CAPACITY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(seq: u32) -> Vec<u8> {
        vec![seq as u8]
    }

    #[test]
    fn in_order_playback() {
        let mut jb = JitterBuffer::default();
        assert_eq!(jb.pop(), Pop::Empty);
        for s in 0..5 {
            assert_eq!(jb.push(s, pkt(s)), PushOutcome::Queued);
        }
        for s in 0..5 {
            assert_eq!(jb.pop(), Pop::Frame(pkt(s)));
        }
        assert_eq!(jb.pop(), Pop::Empty);
        assert_eq!(jb.stats().played, 5);
        assert_eq!(jb.stats().lost, 0);
    }

    #[test]
    fn reordering_within_capacity() {
        // The first packet anchors the sequence; later packets may
        // arrive out of order and are resequenced.
        let mut jb = JitterBuffer::default();
        jb.push(0, pkt(0));
        jb.push(2, pkt(2));
        jb.push(1, pkt(1));
        jb.push(4, pkt(4));
        jb.push(3, pkt(3));
        for s in 0..5 {
            assert_eq!(jb.pop(), Pop::Frame(pkt(s)));
        }
    }

    #[test]
    fn gap_conceals_then_late_packet_is_dropped() {
        let mut jb = JitterBuffer::default();
        jb.push(0, pkt(0));
        jb.push(2, pkt(2));
        assert_eq!(jb.pop(), Pop::Frame(pkt(0)));
        assert_eq!(jb.pop(), Pop::Conceal);
        assert_eq!(jb.pop(), Pop::Frame(pkt(2)));
        // Frame 1 finally shows up: its turn has passed.
        assert_eq!(jb.push(1, pkt(1)), PushOutcome::Late);
        assert_eq!(jb.stats().lost, 1);
        assert_eq!(jb.stats().late, 1);
    }

    #[test]
    fn duplicates_are_dropped() {
        let mut jb = JitterBuffer::default();
        jb.push(0, pkt(0));
        assert_eq!(jb.push(0, pkt(0)), PushOutcome::Duplicate);
        assert_eq!(jb.len(), 1);
        assert_eq!(jb.stats().duplicates, 1);
        assert_eq!(jb.stats().received, 1);
    }

    #[test]
    fn overflow_evicts_oldest_and_counts_loss() {
        let mut jb = JitterBuffer::new(3);
        for s in 0..6 {
            jb.push(s, pkt(s));
        }
        // Frames 0, 1, 2 were evicted as lost; playback resumes at 3.
        assert_eq!(jb.stats().lost, 3);
        assert_eq!(jb.pop(), Pop::Frame(pkt(3)));
        assert_eq!(jb.pop(), Pop::Frame(pkt(4)));
        assert_eq!(jb.pop(), Pop::Frame(pkt(5)));
        assert_eq!(jb.pop(), Pop::Empty);
    }

    #[test]
    fn empty_buffer_does_not_advance_sequence() {
        let mut jb = JitterBuffer::default();
        jb.push(10, pkt(10));
        assert_eq!(jb.pop(), Pop::Frame(pkt(10)));
        // Nothing buffered: repeated pops stay Empty and frame 11,
        // whenever it arrives, is still on time.
        assert_eq!(jb.pop(), Pop::Empty);
        assert_eq!(jb.pop(), Pop::Empty);
        assert_eq!(jb.push(11, pkt(11)), PushOutcome::Queued);
        assert_eq!(jb.pop(), Pop::Frame(pkt(11)));
        assert_eq!(jb.stats().lost, 0);
    }

    #[test]
    fn sequence_wraparound() {
        let mut jb = JitterBuffer::default();
        let seqs = [u32::MAX - 1, u32::MAX, 0, 1];
        // Anchored on the first frame, the rest shuffled.
        for &s in &[seqs[0], seqs[2], seqs[3], seqs[1]] {
            assert_eq!(jb.push(s, pkt(s)), PushOutcome::Queued);
        }
        for &s in &seqs {
            assert_eq!(jb.pop(), Pop::Frame(pkt(s)));
        }
        // A replay of the last pre-wrap frame is late, not a duplicate.
        assert_eq!(jb.push(u32::MAX, pkt(u32::MAX)), PushOutcome::Late);
    }
}

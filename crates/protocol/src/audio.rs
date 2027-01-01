//! Audio datagrams (host → client).
//!
//! Encoded Opus frames travel in unreliable QUIC datagrams next to the
//! video fragments ([`crate::video::KIND_VIDEO`]) and the cursor positions
//! ([`crate::cursor::KIND_CURSOR`]). Audio tolerates loss — the decoder
//! conceals a missing 20 ms frame (PLC) — but unlike the cursor it cannot
//! simply skip to the newest update: every frame is played in sequence, so
//! the receiver runs a small jitter buffer keyed by `seq` (see
//! `ruststream-audio`) and conceals only the gaps that outlast it.
//!
//! The negotiated format is fixed (48 kHz stereo, 20 ms frames), so the
//! datagram carries no format description: a fixed header plus exactly one
//! Opus packet.
//!
//! Fixed layout (little-endian, no serde on this path):
//!
//! | Bytes | Field |
//! |---|---|
//! | 0 | kind ([`KIND_AUDIO`]) |
//! | 1–4 | `seq` u32 (monotonic per session, one per 20 ms frame) |
//! | 5–12 | `timestamp_us` u64 (host capture time, Unix µs, host clock) |
//! | 13… | one Opus packet (1..=[`MAX_AUDIO_PACKET`] bytes) |

use crate::ProtocolError;

/// Datagram type tag for audio frames.
pub const KIND_AUDIO: u8 = 0x03;
/// Fixed header size of an audio datagram.
pub const AUDIO_HEADER_LEN: usize = 13;
/// Largest accepted Opus payload. A 20 ms frame at the negotiated
/// 128 kbit/s is ≈ 320 bytes; this bound leaves generous headroom while
/// keeping a single datagram well inside QUIC datagram limits.
pub const MAX_AUDIO_PACKET: usize = 4000;

/// One encoded audio frame (host → client).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFrame<'a> {
    /// Monotonically increasing per session, one per 20 ms frame.
    pub seq: u32,
    /// Host capture timestamp in microseconds (host clock).
    pub timestamp_us: u64,
    /// Exactly one Opus packet.
    pub payload: &'a [u8],
}

impl<'a> AudioFrame<'a> {
    /// Serialises the header and payload into one datagram.
    ///
    /// # Panics
    /// Panics if `payload` is empty or larger than [`MAX_AUDIO_PACKET`];
    /// encoders in this workspace never produce such packets (the bound is
    /// enforced again on the receiving side by [`AudioFrame::parse`]).
    pub fn to_datagram(&self) -> Vec<u8> {
        assert!(
            !self.payload.is_empty() && self.payload.len() <= MAX_AUDIO_PACKET,
            "audio payload out of bounds"
        );
        let mut out = Vec::with_capacity(AUDIO_HEADER_LEN + self.payload.len());
        out.push(KIND_AUDIO);
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.timestamp_us.to_le_bytes());
        out.extend_from_slice(self.payload);
        out
    }

    /// Parses one datagram. The payload must be non-empty and at most
    /// [`MAX_AUDIO_PACKET`] bytes; anything else is malformed.
    pub fn parse(d: &'a [u8]) -> Result<Self, ProtocolError> {
        if d.len() < AUDIO_HEADER_LEN {
            return Err(ProtocolError::Malformed(
                "audio datagram shorter than header",
            ));
        }
        if d[0] != KIND_AUDIO {
            return Err(ProtocolError::Malformed("unknown datagram kind"));
        }
        let payload = &d[AUDIO_HEADER_LEN..];
        if payload.is_empty() {
            return Err(ProtocolError::Malformed("empty audio payload"));
        }
        if payload.len() > MAX_AUDIO_PACKET {
            return Err(ProtocolError::Malformed("audio payload too large"));
        }
        Ok(Self {
            seq: u32::from_le_bytes([d[1], d[2], d[3], d[4]]),
            timestamp_us: u64::from_le_bytes([d[5], d[6], d[7], d[8], d[9], d[10], d[11], d[12]]),
            payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        for (seq, ts, payload) in [
            (0u32, 0u64, &[0xF8, 0x01][..]),
            (u32::MAX, u64::MAX, &[0xAB; 320][..]),
            (42, 1_700_000_000_000_000, &[7u8; 1][..]),
        ] {
            let f = AudioFrame {
                seq,
                timestamp_us: ts,
                payload,
            };
            let d = f.to_datagram();
            assert_eq!(d.len(), AUDIO_HEADER_LEN + payload.len());
            assert_eq!(AudioFrame::parse(&d).expect("parse"), f);
        }
    }

    #[test]
    fn rejects_bad_datagrams() {
        // Shorter than the header.
        assert!(AudioFrame::parse(&[]).is_err());
        assert!(AudioFrame::parse(&[KIND_AUDIO; AUDIO_HEADER_LEN - 1]).is_err());
        // Header only: empty payload.
        assert!(AudioFrame::parse(&[KIND_AUDIO; AUDIO_HEADER_LEN]).is_err());
        // Wrong kind byte.
        let f = AudioFrame {
            seq: 1,
            timestamp_us: 2,
            payload: &[1, 2, 3],
        };
        let mut d = f.to_datagram();
        d[0] = crate::cursor::KIND_CURSOR;
        assert!(AudioFrame::parse(&d).is_err());
        // Payload above the bound.
        let mut big = vec![0u8; AUDIO_HEADER_LEN + MAX_AUDIO_PACKET + 1];
        big[0] = KIND_AUDIO;
        assert!(AudioFrame::parse(&big).is_err());
        // Exactly at the bound: accepted.
        let mut max = vec![0u8; AUDIO_HEADER_LEN + MAX_AUDIO_PACKET];
        max[0] = KIND_AUDIO;
        let parsed = AudioFrame::parse(&max).expect("max-size payload");
        assert_eq!(parsed.payload.len(), MAX_AUDIO_PACKET);
    }
}

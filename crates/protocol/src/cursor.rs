//! Remote cursor position datagrams.
//!
//! The cursor *position* changes at pointer rate and tolerates loss, so it
//! travels in unreliable QUIC datagrams next to the video fragments
//! ([`crate::video::KIND_VIDEO`]), with the same policy: **the newest
//! update wins** — there is no reassembly and a lost update is simply
//! superseded by the next one. The cursor *shape* is rare and must not be
//! lost, so it travels on the reliable control stream instead
//! ([`crate::ControlMessage::CursorShape`]).
//!
//! Coordinates are normalised to `0..=ABS_MAX` over the streamed display,
//! exactly like absolute input events ([`crate::InputEvent::MouseMoveAbs`]),
//! so host-side resolution scaling stays transparent to the client.
//!
//! Fixed layout (10 bytes, little-endian, no serde on this path either):
//!
//! | Bytes | Field |
//! |---|---|
//! | 0 | kind ([`KIND_CURSOR`]) |
//! | 1–4 | `seq` u32 (monotonic per session; informational) |
//! | 5–6 | `x` u16 normalised |
//! | 7–8 | `y` u16 normalised |
//! | 9 | `visible` (0 or 1) |

use crate::ProtocolError;

/// Datagram type tag for cursor position updates.
pub const KIND_CURSOR: u8 = 0x02;
/// Exact size of a cursor position datagram.
pub const CURSOR_DATAGRAM_LEN: usize = 10;

/// One cursor position update (host → client).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorPosition {
    /// Monotonically increasing per session. Receivers may use it to drop
    /// out-of-order updates; the newest one wins either way.
    pub seq: u32,
    /// Normalised position over the streamed display (`0..=ABS_MAX`).
    pub x: u16,
    pub y: u16,
    pub visible: bool,
}

impl CursorPosition {
    /// Serialises into a fixed-size datagram.
    pub fn to_datagram(&self) -> [u8; CURSOR_DATAGRAM_LEN] {
        let mut out = [0u8; CURSOR_DATAGRAM_LEN];
        out[0] = KIND_CURSOR;
        out[1..5].copy_from_slice(&self.seq.to_le_bytes());
        out[5..7].copy_from_slice(&self.x.to_le_bytes());
        out[7..9].copy_from_slice(&self.y.to_le_bytes());
        out[9] = u8::from(self.visible);
        out
    }

    /// Parses one datagram. The length must match exactly and `visible`
    /// must be 0 or 1; anything else is malformed.
    pub fn parse(d: &[u8]) -> Result<Self, ProtocolError> {
        if d.len() != CURSOR_DATAGRAM_LEN {
            return Err(ProtocolError::Malformed("bad cursor datagram length"));
        }
        if d[0] != KIND_CURSOR {
            return Err(ProtocolError::Malformed("unknown datagram kind"));
        }
        let visible = match d[9] {
            0 => false,
            1 => true,
            _ => return Err(ProtocolError::Malformed("invalid cursor visibility")),
        };
        Ok(Self {
            seq: u32::from_le_bytes([d[1], d[2], d[3], d[4]]),
            x: u16::from_le_bytes([d[5], d[6]]),
            y: u16::from_le_bytes([d[7], d[8]]),
            visible,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ABS_MAX;

    #[test]
    fn roundtrip() {
        for p in [
            CursorPosition {
                seq: 0,
                x: 0,
                y: 0,
                visible: false,
            },
            CursorPosition {
                seq: u32::MAX,
                x: ABS_MAX,
                y: ABS_MAX,
                visible: true,
            },
            CursorPosition {
                seq: 42,
                x: 32_768,
                y: 12_345,
                visible: true,
            },
        ] {
            assert_eq!(CursorPosition::parse(&p.to_datagram()).expect("parse"), p);
        }
    }

    #[test]
    fn rejects_truncated_and_padded() {
        let p = CursorPosition {
            seq: 1,
            x: 2,
            y: 3,
            visible: true,
        };
        let d = p.to_datagram();
        assert!(CursorPosition::parse(&[]).is_err());
        assert!(CursorPosition::parse(&d[..CURSOR_DATAGRAM_LEN - 1]).is_err());
        let mut padded = d.to_vec();
        padded.push(0);
        assert!(CursorPosition::parse(&padded).is_err());
    }

    #[test]
    fn rejects_unknown_kind_and_bad_visibility() {
        let p = CursorPosition {
            seq: 1,
            x: 2,
            y: 3,
            visible: true,
        };
        let mut d = p.to_datagram();
        d[0] = crate::video::KIND_VIDEO;
        assert!(CursorPosition::parse(&d).is_err());
        let mut d = p.to_datagram();
        d[9] = 2;
        assert!(CursorPosition::parse(&d).is_err());
    }
}

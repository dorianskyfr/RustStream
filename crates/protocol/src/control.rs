//! Messages exchanged on the reliable control stream.
//!
//! Session establishment:
//!
//! ```text
//! client                                   host
//!   | --- QUIC + TLS 1.3, mutual certs ---> |
//!   | -- Hello ----------------------------> |  host checks the client fingerprint
//!   | <------- PairingRequired{commitment} - |  (unknown client, or client asks)
//!   | -- PairingNonce{Nc} -----------------> |
//!   | <-------------- PairingReveal{Nh} ---- |  client checks the commitment
//!   |   both show the same 6-digit code; both users confirm
//!   | <---------------------------- Welcome |  or Rejected
//!   | <======== video datagrams ============ |
//!   | ========= input stream =============> |
//! ```

use serde::{Deserialize, Serialize};

use crate::gamepad::GamepadState;
use crate::{MAX_MESSAGE_SIZE, MAX_NAME_LEN, PROTOCOL_VERSION, ProtocolError};

/// Largest frame dimension accepted on the wire (covers 8K).
pub const MAX_DIMENSION: u32 = 8192;
/// Largest cursor shape dimension accepted on the wire. Real pointer
/// shapes are far smaller; the framed-message size limit
/// ([`MAX_MESSAGE_SIZE`]) bounds the total payload further, see
/// [`ControlMessage::CursorShape`].
pub const MAX_CURSOR_DIMENSION: u32 = 256;
/// Highest frame rate accepted on the wire.
pub const MAX_FPS: u16 = 360;
/// Highest bitrate accepted on the wire, in kbit/s (2 Gbit/s).
pub const MAX_BITRATE_KBPS: u32 = 2_000_000;

/// Video codecs that may be negotiated. A peer only advertises codecs it can
/// actually encode/decode on the current hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

/// What the client asks for. The host clamps it to what it can deliver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamRequest {
    /// Preferred display index on the host (0 = primary).
    pub display: u32,
    /// Upper bound for the streamed resolution (0 = native).
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u16,
    pub bitrate_kbps: u32,
    /// Codecs the client can decode, in order of preference.
    pub codecs: Vec<VideoCodec>,
    /// Whether the client wants the host's system audio (Opus over
    /// datagrams, fixed 48 kHz stereo format — see [`crate::audio`]).
    ///
    /// Appended at the end of the struct. `PROTOCOL_VERSION` is
    /// deliberately *not* bumped: pre-1.0 both peers are always upgraded
    /// together, so the changed postcard layout never crosses versions
    /// in practice (same reasoning as `ControlMessage::CursorShape`).
    pub audio: bool,
}

/// First message sent by the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u16,
    pub device_name: String,
    pub request: StreamRequest,
    /// The client does not know this host yet and requires a pairing
    /// ceremony (code shown on both screens) even if the host already trusts
    /// the client. Without it, the client could not verify the host.
    pub request_pairing: bool,
}

/// A display available for streaming on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub primary: bool,
}

/// Parameters of the running video stream, decided by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionParams {
    pub codec: VideoCodec,
    pub display: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub bitrate_kbps: u32,
    /// Whether the host streams its system audio in this session (the
    /// client asked for it and the host accepted). Appended at the end;
    /// `PROTOCOL_VERSION` unchanged, see [`StreamRequest::audio`].
    pub audio: bool,
}

/// Why a host refused a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RejectReason {
    /// The peers do not speak a compatible protocol version.
    VersionMismatch,
    /// The host user refused (or did not answer) the pairing request.
    PairingDenied,
    /// The host does not accept new pairings right now.
    PairingDisabled,
    /// Another session is already active.
    Busy,
    /// Too many failed attempts from this address.
    RateLimited,
    /// No codec in common between host and client.
    NoCommonCodec,
    /// The request was malformed.
    InvalidRequest,
    /// Unexpected host-side failure (capture or encoder unavailableâ€¦).
    HostError,
}

impl std::fmt::Display for RejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::VersionMismatch => "incompatible protocol version",
            Self::PairingDenied => "pairing denied by the host",
            Self::PairingDisabled => "the host does not accept new devices",
            Self::Busy => "the host is already in a session",
            Self::RateLimited => "too many attempts, try again later",
            Self::NoCommonCodec => "no video codec in common",
            Self::InvalidRequest => "invalid request",
            Self::HostError => "host error",
        };
        f.write_str(s)
    }
}

/// Every message that can travel on the control stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlMessage {
    Hello(Hello),
    /// Host → client: pairing ceremony starts. Carries the host's commitment
    /// to its random nonce (commit–reveal; see `ruststream-security`).
    PairingRequired {
        commitment: [u8; 32],
    },
    /// Client → host: the client's random pairing nonce.
    PairingNonce {
        nonce: [u8; 32],
    },
    /// Host → client: the host nonce, which must match the commitment. Both
    /// sides then display the same 6-digit code; both users must confirm.
    PairingReveal {
        nonce: [u8; 32],
    },
    Welcome {
        host_name: String,
        session: SessionParams,
        displays: Vec<DisplayInfo>,
    },
    Rejected {
        reason: RejectReason,
    },
    /// The stream parameters changed (e.g. the host display resolution
    /// changed). The next video frame is a keyframe with the new parameters.
    SessionChanged(SessionParams),
    /// Client â†’ host: the decoder lost its reference, send an IDR frame.
    RequestKeyframe,
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
    /// Periodic client statistics, used by the host for adaptation.
    ClientReport {
        frames_decoded: u32,
        frames_dropped: u32,
        decode_us_p50: u32,
        /// Median of the client's *estimated* display latency
        /// (capture → presentation, from the monotonic timestamps in
        /// the video header and the time-sync offset), when a clock
        /// estimate is available. It is an estimate, not a measurement:
        /// the two monotonic clocks are never directly comparable.
        ///
        /// Appended at the end of the struct. `PROTOCOL_VERSION` is
        /// deliberately *not* bumped: pre-1.0 both peers are always
        /// upgraded together (same reasoning as `StreamRequest::audio`).
        display_latency_us_p50: Option<u32>,
    },
    /// Orderly shutdown. The sender closes the connection afterwards.
    Goodbye {
        reason: String,
    },
    /// Host → client: the remote cursor shape changed. Shapes are rare and
    /// must not be lost, so they travel on this reliable stream; only the
    /// position uses datagrams ([`crate::cursor`]). `rgba` is tightly
    /// packed RGBA8, converted by the host from the DXGI shape (colour
    /// shapes keep their premultiplied alpha unchanged).
    ///
    /// This variant is appended at the end of the enum so the postcard
    /// indices of every existing variant are unchanged. `PROTOCOL_VERSION`
    /// is deliberately *not* bumped: the message is purely additive, and
    /// pre-1.0 both peers are always upgraded together — a peer that does
    /// not know this variant is never paired with one that sends it.
    CursorShape {
        width: u32,
        height: u32,
        /// Hotspot offset from the shape's top-left corner, in pixels.
        hotspot_x: u32,
        hotspot_y: u32,
        rgba: Vec<u8>,
    },
    /// Client → host: complete snapshot of one local gamepad (see
    /// [`crate::gamepad`]). Sent on change (and as a heartbeat), never as
    /// deltas, so the host's virtual pad always mirrors the newest state.
    ///
    /// Appended at the end of the enum, like `CursorShape`, so the
    /// postcard indices of every existing variant are unchanged and
    /// `PROTOCOL_VERSION` is not bumped: the message is purely additive
    /// and pre-1.0 peers are always upgraded together.
    GamepadState(GamepadState),
    /// Client → host: the gamepad in `slot` was disconnected. The host
    /// applies a neutral state and unplugs the virtual pad.
    ///
    /// Appended at the end of the enum; see `GamepadState` above for the
    /// versioning reasoning.
    GamepadRemoved {
        slot: u8,
    },
    /// Client → host: first half of an NTP-style clock synchronisation
    /// exchange. `client_send_us` is the client's monotonic clock (µs)
    /// when the request was sent. The host answers with
    /// [`ControlMessage::TimeSyncResponse`]; from the four timestamps
    /// the client estimates the offset between the two monotonic clocks
    /// and can then interpret the `captured_at_us` stamp of every video
    /// frame. The result is an *estimate* of the display latency, never
    /// an exact measurement.
    ///
    /// Appended at the end of the enum; see `GamepadState` above for the
    /// versioning reasoning.
    TimeSyncRequest {
        client_send_us: u64,
    },
    /// Host → client: answer to [`ControlMessage::TimeSyncRequest`],
    /// echoing `client_send_us` and adding the host monotonic clock
    /// (µs) at reception and at emission, so the client can subtract
    /// the host's processing time from the round trip.
    ///
    /// Appended at the end of the enum; see `GamepadState` above for the
    /// versioning reasoning.
    TimeSyncResponse {
        client_send_us: u64,
        host_recv_us: u64,
        host_send_us: u64,
    },
}

fn check_name(name: &str) -> Result<(), ProtocolError> {
    if name.len() > MAX_NAME_LEN {
        return Err(ProtocolError::Malformed("name too long"));
    }
    if name.chars().any(char::is_control) {
        return Err(ProtocolError::Malformed("control character in name"));
    }
    Ok(())
}

impl StreamRequest {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.max_width > MAX_DIMENSION || self.max_height > MAX_DIMENSION {
            return Err(ProtocolError::Malformed("resolution out of range"));
        }
        if self.fps == 0 || self.fps > MAX_FPS {
            return Err(ProtocolError::Malformed("fps out of range"));
        }
        if self.bitrate_kbps == 0 || self.bitrate_kbps > MAX_BITRATE_KBPS {
            return Err(ProtocolError::Malformed("bitrate out of range"));
        }
        if self.codecs.is_empty() || self.codecs.len() > 8 {
            return Err(ProtocolError::Malformed("invalid codec list"));
        }
        Ok(())
    }
}

impl Hello {
    pub fn new(
        device_name: impl Into<String>,
        request: StreamRequest,
        request_pairing: bool,
    ) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            device_name: device_name.into(),
            request,
            request_pairing,
        }
    }

    pub fn validate(&self) -> Result<(), ProtocolError> {
        check_name(&self.device_name)?;
        self.request.validate()
    }
}

impl SessionParams {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.width == 0
            || self.height == 0
            || self.width > MAX_DIMENSION
            || self.height > MAX_DIMENSION
        {
            return Err(ProtocolError::Malformed("resolution out of range"));
        }
        if self.fps == 0 || self.fps > MAX_FPS {
            return Err(ProtocolError::Malformed("fps out of range"));
        }
        Ok(())
    }
}

impl ControlMessage {
    /// Semantic validation applied to every decoded message, on top of the
    /// structural validation done by the decoder.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        match self {
            Self::Hello(h) => h.validate(),
            Self::Welcome {
                host_name,
                session,
                displays,
            } => {
                check_name(host_name)?;
                session.validate()?;
                if displays.len() > 16 {
                    return Err(ProtocolError::Malformed("too many displays"));
                }
                displays.iter().try_for_each(|d| check_name(&d.name))
            }
            Self::SessionChanged(s) => s.validate(),
            Self::Goodbye { reason } => {
                if reason.len() > 256 {
                    Err(ProtocolError::Malformed("reason too long"))
                } else {
                    Ok(())
                }
            }
            Self::CursorShape {
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba,
            } => {
                if *width == 0
                    || *width > MAX_CURSOR_DIMENSION
                    || *height == 0
                    || *height > MAX_CURSOR_DIMENSION
                {
                    return Err(ProtocolError::Malformed("cursor shape out of range"));
                }
                if *hotspot_x >= *width || *hotspot_y >= *height {
                    return Err(ProtocolError::Malformed("cursor hotspot out of bounds"));
                }
                if rgba.len() != (*width as usize) * (*height as usize) * 4 {
                    return Err(ProtocolError::Malformed("cursor shape size mismatch"));
                }
                // The shape must fit in a single framed control message,
                // with room to spare for the other fields and the postcard
                // overhead (a full 256×256 shape therefore cannot be sent;
                // real pointer shapes are far below this bound).
                if rgba.len() > MAX_MESSAGE_SIZE - 256 {
                    return Err(ProtocolError::Malformed("cursor shape too large"));
                }
                Ok(())
            }
            Self::GamepadState(s) => s.validate(),
            Self::GamepadRemoved { slot } => {
                if *slot >= crate::gamepad::MAX_GAMEPADS {
                    Err(ProtocolError::Malformed("gamepad slot out of range"))
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> StreamRequest {
        StreamRequest {
            display: 0,
            max_width: 1920,
            max_height: 1080,
            fps: 60,
            bitrate_kbps: 20_000,
            codecs: vec![VideoCodec::H264],
            audio: true,
        }
    }

    #[test]
    fn hello_validation() {
        assert!(Hello::new("Desk", request(), false).validate().is_ok());
        assert!(
            Hello::new("x".repeat(65), request(), false)
                .validate()
                .is_err()
        );
        assert!(
            Hello::new("bad\u{0007}", request(), false)
                .validate()
                .is_err()
        );
        let mut r = request();
        r.fps = 0;
        assert!(Hello::new("Desk", r, false).validate().is_err());
        let mut r = request();
        r.codecs.clear();
        assert!(Hello::new("Desk", r, false).validate().is_err());
    }

    #[test]
    fn roundtrip_postcard() {
        let msg = ControlMessage::Hello(Hello::new("Desk", request(), false));
        let bytes = postcard::to_allocvec(&msg).expect("encode");
        let back: ControlMessage = postcard::from_bytes(&bytes).expect("decode");
        assert_eq!(msg, back);
    }

    fn cursor_shape(width: u32, height: u32) -> ControlMessage {
        ControlMessage::CursorShape {
            width,
            height,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![0xAB; (width * height * 4) as usize],
        }
    }

    #[test]
    fn cursor_shape_roundtrip_and_validation() {
        let msg = cursor_shape(32, 48);
        assert!(msg.validate().is_ok());
        let bytes = postcard::to_allocvec(&msg).expect("encode");
        let back: ControlMessage = postcard::from_bytes(&bytes).expect("decode");
        assert_eq!(msg, back);

        // Zero or oversized dimensions.
        assert!(cursor_shape(0, 32).validate().is_err());
        assert!(cursor_shape(32, 0).validate().is_err());
        assert!(
            cursor_shape(MAX_CURSOR_DIMENSION + 1, 32)
                .validate()
                .is_err()
        );
        // A full-size shape is structurally sound but cannot fit in one
        // framed message (64 KiB), so validation rejects it too.
        assert!(
            cursor_shape(MAX_CURSOR_DIMENSION, MAX_CURSOR_DIMENSION)
                .validate()
                .is_err()
        );
        // Hotspot outside the shape.
        let mut m = cursor_shape(32, 32);
        if let ControlMessage::CursorShape { hotspot_x, .. } = &mut m {
            *hotspot_x = 32;
        }
        assert!(m.validate().is_err());
        // Pixel buffer not matching the declared dimensions.
        let mut m = cursor_shape(32, 32);
        if let ControlMessage::CursorShape { rgba, .. } = &mut m {
            rgba.pop();
        }
        assert!(m.validate().is_err());
    }
}

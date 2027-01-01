//! RustStream wire protocol.
//!
//! The protocol runs over QUIC (see `ruststream-network`) and is split by
//! delivery requirements:
//!
//! * **Control** — one bidirectional, reliable, ordered stream carrying
//!   [`ControlMessage`]s (handshake, pairing, keyframe requests, pings).
//! * **Input** — one client→host unidirectional reliable stream carrying
//!   [`InputEvent`]s. It is separate from control so a large control message
//!   can never delay a key press, and reliable so a key-up is never lost.
//! * **Video** — unreliable QUIC datagrams carrying fragments of encoded
//!   frames ([`video`]). A lost fragment invalidates one frame only; the client
//!   then asks for a keyframe instead of waiting for a retransmission.
//! * **Cursor** — unreliable QUIC datagrams carrying the host pointer
//!   position ([`cursor`]); the newest update wins. The pointer shape, which
//!   is rare and must not be lost, travels on the control stream.
//! * **Audio** — unreliable QUIC datagrams carrying one Opus frame each
//!   ([`audio`]); loss is concealed by the decoder (PLC) after a short
//!   jitter buffer, never retransmitted.
//! * **Gamepad** — complete pad snapshots ([`gamepad`]) travel on the
//!   control stream as `ControlMessage::GamepadState`: reliable and
//!   self-replacing, so a button can never stay stuck on the host.
//! * **Rendezvous** — plain UDP datagrams exchanged with the relay
//!   ([`rendezvous`]) *before* any QUIC connection exists: session codes,
//!   address introduction and NAT hole punching setup. The relay only ever
//!   forwards opaque QUIC packets afterwards.
//!
//! Stream messages are encoded with `postcard` and framed with a little-endian
//! `u32` length prefix ([`framing`]). Video datagrams use a fixed binary header
//! so that the hot path never goes through serde.

pub mod audio;
pub mod control;
pub mod cursor;
pub mod framing;
pub mod gamepad;
pub mod input;
pub mod rendezvous;
pub mod video;

pub use control::*;
pub use gamepad::GamepadState;
pub use input::*;

/// Wire protocol version. Bump on any incompatible change to messages or framing.
pub const PROTOCOL_VERSION: u16 = 2;

/// QUIC ALPN identifier. Includes the major protocol version so incompatible
/// peers fail during the TLS handshake instead of mid-session.
pub const ALPN: &[u8] = b"ruststream/2";

/// Default UDP port of the host QUIC endpoint.
pub const DEFAULT_PORT: u16 = 47800;

/// UDP port used for LAN discovery beacons.
pub const DISCOVERY_PORT: u16 = 47801;

/// Default UDP port of the rendezvous relay (see [`rendezvous`]).
pub use rendezvous::RELAY_PORT;

/// Upper bound for a single framed stream message. Anything larger is rejected
/// as malformed before any allocation happens.
pub const MAX_MESSAGE_SIZE: usize = 64 * 1024;

/// Maximum length accepted for human-readable names (device names, reasons).
pub const MAX_NAME_LEN: usize = 64;

/// Errors produced while encoding or decoding protocol data.
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("message too large: {0} bytes (max {MAX_MESSAGE_SIZE})")]
    TooLarge(usize),
    #[error("malformed message: {0}")]
    Malformed(&'static str),
    #[error("serialization error: {0}")]
    Codec(#[from] postcard::Error),
}

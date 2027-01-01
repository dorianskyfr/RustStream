//! Encoded audio frames over QUIC datagrams.

use bytes::Bytes;
use quinn::Connection;
use ruststream_protocol::audio::AudioFrame;

use crate::Result;

/// Sends one audio frame as a single datagram.
///
/// Fire-and-forget, like the cursor path: a frame dropped under
/// congestion is concealed by the receiver's decoder (PLC) after its
/// jitter buffer, so nothing is ever retransmitted.
pub fn send_audio(conn: &Connection, frame: AudioFrame<'_>) -> Result<()> {
    conn.send_datagram(Bytes::from(frame.to_datagram()))?;
    Ok(())
}

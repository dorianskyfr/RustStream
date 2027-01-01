//! Remote cursor positions over QUIC datagrams.

use bytes::Bytes;
use quinn::Connection;
use ruststream_protocol::cursor::CursorPosition;

use crate::Result;

/// Sends one cursor position update as a single datagram.
///
/// Fire-and-forget, like the video path but without fragmentation: if the
/// datagram is dropped under congestion the next position update
/// supersedes it, so nothing is ever retransmitted.
pub fn send_cursor(conn: &Connection, pos: CursorPosition) -> Result<()> {
    conn.send_datagram(Bytes::copy_from_slice(&pos.to_datagram()))?;
    Ok(())
}

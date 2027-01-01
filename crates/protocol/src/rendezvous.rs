//! Rendezvous protocol between peers and the relay (phase 5).
//!
//! The relay is a *dumb* rendezvous point and UDP forwarder. It helps two
//! peers that cannot reach each other directly (NAT, no port forwarding)
//! find each other, then forwards their opaque QUIC packets. It never sees
//! session content: the QUIC connection stays end-to-end encrypted and
//! authenticated between the two devices (TLS fingerprint pinning / SAS
//! pairing), exactly as on a LAN.
//!
//! ```text
//! host (rendezvous socket)  --- Register{code, fingerprint, candidates} --> relay
//! host                      <-- Registered{token} ------------------------ relay
//! host (QUIC socket)        --- Bind{token, Host} -----------------------> relay
//! client (rendezvous sock.) --- Join{code, fingerprint, candidates} ----> relay
//! client                    <-- Joined{token} + Introduce{host addrs} ---- relay
//! host                      <-- Introduce{client candidates} ----------- relay
//! client (QUIC socket)      --- Bind{token, Client} ---------------------> relay
//! host                      <-- Introduce{client QUIC addr} ------------- relay
//! client == QUIC handshake to the *relay* address, forwarded to the host ==
//! both   == direct QUIC attempts to the introduced addresses (hole punch) ==
//! ```
//!
//! Two sockets per peer are involved, and the distinction matters:
//!
//! * the **rendezvous socket** (plain UDP, ephemeral) carries the messages
//!   of this module;
//! * the **QUIC socket** (the Quinn endpoint) carries the session. Its
//!   public address — the NAT mapping the relay must forward to — cannot be
//!   declared, only *observed*: that is what the one-way `Bind` datagram is
//!   for. It is sent from a handle cloned from the endpoint's socket, so it
//!   provably comes from the same local address as the QUIC traffic.
//!
//! The session `code` is a rendezvous *identifier*, not an authentication
//! secret: knowing it only lets a client ask the relay to introduce it to
//! the host. The host still requires the usual pairing (SAS) or a pinned
//! fingerprint before any frame or input flows. See SECURITY.md.
//!
//! Messages are postcard-encoded, one per UDP datagram, strictly parsed
//! (bounded size, no trailing bytes, semantic validation) — same rules as
//! the rest of the protocol.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use serde::{Deserialize, Serialize};

use crate::ProtocolError;

/// Default UDP port of the relay.
pub const RELAY_PORT: u16 = 47802;

/// Upper bound for one rendezvous datagram. Anything larger is dropped
/// before parsing.
pub const MAX_RENDEZVOUS_SIZE: usize = 512;

/// Maximum number of candidate addresses a peer may declare.
pub const MAX_CANDIDATES: usize = 4;

/// Session-code length (characters).
pub const CODE_LEN: usize = 6;

/// A socket address on the wire. `std::net` types have no serde impls, so
/// addresses travel as raw octets + port and are validated on decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireAddr {
    pub ip: WireIp,
    pub port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireIp {
    V4([u8; 4]),
    V6([u8; 16]),
}

impl From<SocketAddr> for WireAddr {
    fn from(addr: SocketAddr) -> Self {
        match addr {
            SocketAddr::V4(a) => Self {
                ip: WireIp::V4(a.ip().octets()),
                port: a.port(),
            },
            SocketAddr::V6(a) => Self {
                ip: WireIp::V6(a.ip().octets()),
                port: a.port(),
            },
        }
    }
}

impl From<WireAddr> for SocketAddr {
    fn from(addr: WireAddr) -> Self {
        match addr.ip {
            WireIp::V4(o) => SocketAddr::new(IpAddr::V4(Ipv4Addr::from(o)), addr.port),
            WireIp::V6(o) => SocketAddr::new(IpAddr::V6(Ipv6Addr::from(o)), addr.port),
        }
    }
}

/// Which side of a rendezvous session a `Bind` datagram speaks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Host,
    Client,
}

/// Why the relay refused a rendezvous request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelayErrorKind {
    /// No live registration exists for this session code.
    UnknownCode,
    /// The code is already registered by a different host.
    CodeTaken,
    /// A client is already joined to this session.
    SessionFull,
    /// The relay has no room for another session.
    RelayFull,
}

/// One rendezvous datagram. See the module documentation for the flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RendezvousMessage {
    /// Host → relay (rendezvous socket): publish `code` and declare the
    /// QUIC endpoint's candidate addresses (LAN addresses + port).
    Register {
        code: [u8; CODE_LEN],
        /// SHA-256 fingerprint of the host's device certificate. Lets a
        /// client (and the relay's logs) tell registrations apart; it is
        /// public information, announced in LAN beacons too.
        host_fingerprint: [u8; 32],
        candidates: Vec<WireAddr>,
    },
    /// Relay → host: registration accepted; `token` correlates the
    /// following `Bind`. The token is a correlation nonce, not a secret —
    /// it travels in clear UDP like everything in this module.
    Registered { token: [u8; 16] },
    /// Client → relay (rendezvous socket): ask to be introduced to the
    /// host that published `code`.
    Join {
        code: [u8; CODE_LEN],
        /// SHA-256 fingerprint of the client's device certificate.
        /// Public information (the host sees it in the TLS handshake
        /// anyway); the relay uses it for exactly one thing: letting
        /// the *same* device reclaim the client slot of its session
        /// after a reconnect — from a fresh rendezvous socket, hence a
        /// new source address — while still refusing any other device.
        /// It authenticates nothing: the session's TLS pinning / SAS
        /// pairing remains the only authentication (see SECURITY.md).
        client_fingerprint: [u8; 32],
        candidates: Vec<WireAddr>,
    },
    /// Relay → client: the client is joined to the session.
    Joined { token: [u8; 16] },
    /// Peer → relay, sent **from the QUIC socket**: "forward QUIC packets
    /// for `token` to/from the source address of this datagram". One-way:
    /// the relay never answers on the QUIC socket (its datagrams would be
    /// discarded by Quinn anyway).
    Bind { token: [u8; 16], role: Role },
    /// Relay → peer (rendezvous socket): the other peer's addresses.
    /// `peer_quic_addr` is the address the relay *observed* for the peer's
    /// QUIC socket (its public NAT mapping) once the peer has bound; it is
    /// `None` until then. Sent once at join time and again whenever the
    /// peer binds, so receivers should treat it as an idempotent update.
    Introduce {
        peer_quic_addr: Option<WireAddr>,
        peer_candidates: Vec<WireAddr>,
    },
    /// Relay → peer: the request was refused.
    RelayError { kind: RelayErrorKind },
}

impl RendezvousMessage {
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        let data = postcard::to_allocvec(self)?;
        if data.len() > MAX_RENDEZVOUS_SIZE {
            return Err(ProtocolError::TooLarge(data.len()));
        }
        Ok(data)
    }

    /// Strictly parses one datagram. Returns `None` for anything
    /// unexpected (oversized, trailing bytes, invalid values) — callers
    /// drop such datagrams silently, as with LAN beacons.
    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() > MAX_RENDEZVOUS_SIZE {
            return None;
        }
        let (msg, rest) = postcard::take_from_bytes::<Self>(data).ok()?;
        if !rest.is_empty() || !msg.is_valid() {
            return None;
        }
        Some(msg)
    }

    fn is_valid(&self) -> bool {
        let candidates_ok =
            |c: &[WireAddr]| c.len() <= MAX_CANDIDATES && c.iter().all(|a| a.port != 0);
        match self {
            Self::Register {
                code, candidates, ..
            } => SessionCode::from_bytes(*code).is_some() && candidates_ok(candidates),
            Self::Join {
                code, candidates, ..
            } => SessionCode::from_bytes(*code).is_some() && candidates_ok(candidates),
            Self::Introduce {
                peer_quic_addr,
                peer_candidates,
            } => peer_quic_addr.is_none_or(|a| a.port != 0) && candidates_ok(peer_candidates),
            Self::Registered { .. } | Self::Joined { .. } | Self::Bind { .. } => true,
            Self::RelayError { .. } => true,
        }
    }
}

/// A 6-character session code over the Crockford base32 alphabet
/// (no `I`, `L`, `O`, `U`: nothing that looks like another character).
///
/// 6 characters × 5 bits = 30 bits ≈ 1.1 billion codes. That is plenty for
/// a rendezvous identifier — it is **not** a password: the relay expires
/// codes quickly, refuses collisions, and the host's pairing/pinning check
/// is what actually authenticates the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionCode([u8; CODE_LEN]);

impl SessionCode {
    /// Crockford base32 alphabet, in value order.
    pub const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

    /// Builds a code from 4 random bytes (30 bits used). The caller
    /// supplies OS randomness; keeping it an argument makes the mapping
    /// itself a pure, testable function.
    pub fn from_random(random: &[u8; 4]) -> Self {
        let bits = u32::from_be_bytes(*random) >> 2;
        let mut code = [0u8; CODE_LEN];
        for (i, c) in code.iter_mut().enumerate() {
            let v = (bits >> (25 - 5 * i)) & 0x1f;
            *c = Self::ALPHABET[v as usize];
        }
        Self(code)
    }

    /// Parses raw wire bytes; they must be exactly the canonical form.
    pub fn from_bytes(bytes: [u8; CODE_LEN]) -> Option<Self> {
        bytes
            .iter()
            .all(|b| Self::ALPHABET.contains(b))
            .then_some(Self(bytes))
    }

    /// Normalises user input: case-insensitive, ignores spaces and
    /// dashes, and maps the classic confusables (`O`→`0`, `I`/`L`→`1`).
    pub fn normalize(input: &str) -> Option<Self> {
        let mut code = [0u8; CODE_LEN];
        let mut n = 0;
        for ch in input.chars() {
            if ch == '-' || ch.is_whitespace() {
                continue;
            }
            let up = ch.to_ascii_uppercase();
            let mapped = match up {
                'O' => '0',
                'I' | 'L' => '1',
                c => c,
            };
            if !mapped.is_ascii() || n >= CODE_LEN {
                return None;
            }
            let b = mapped as u8;
            if !Self::ALPHABET.contains(&b) {
                return None;
            }
            code[n] = b;
            n += 1;
        }
        (n == CODE_LEN).then_some(Self(code))
    }

    pub fn to_bytes(self) -> [u8; CODE_LEN] {
        self.0
    }

    pub fn as_str(&self) -> &str {
        // Invariant: every byte is in ALPHABET, hence ASCII.
        std::str::from_utf8(&self.0).unwrap_or("")
    }

    /// Human form with a separating dash: `ABC-123`.
    pub fn display(&self) -> String {
        let s = self.as_str();
        format!("{}-{}", &s[..3], &s[3..])
    }
}

impl std::fmt::Display for SessionCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> WireAddr {
        s.parse::<SocketAddr>().expect("addr").into()
    }

    #[test]
    fn wire_addr_roundtrip() {
        for s in ["192.168.1.20:47800", "[2001:db8::1]:47802", "0.0.0.0:1"] {
            let a: SocketAddr = s.parse().expect("parse");
            assert_eq!(SocketAddr::from(WireAddr::from(a)), a);
        }
    }

    #[test]
    fn message_roundtrip_and_strictness() {
        let msgs = [
            RendezvousMessage::Register {
                code: SessionCode::normalize("ABC123").expect("code").to_bytes(),
                host_fingerprint: [7u8; 32],
                candidates: vec![addr("192.168.1.20:47800")],
            },
            RendezvousMessage::Registered { token: [1u8; 16] },
            RendezvousMessage::Join {
                code: SessionCode::normalize("XYZ-789").expect("code").to_bytes(),
                client_fingerprint: [8u8; 32],
                candidates: vec![],
            },
            RendezvousMessage::Joined { token: [2u8; 16] },
            RendezvousMessage::Bind {
                token: [3u8; 16],
                role: Role::Client,
            },
            RendezvousMessage::Introduce {
                peer_quic_addr: Some(addr("203.0.113.9:51234")),
                peer_candidates: vec![addr("10.0.0.4:47800")],
            },
            RendezvousMessage::Introduce {
                peer_quic_addr: None,
                peer_candidates: vec![],
            },
            RendezvousMessage::RelayError {
                kind: RelayErrorKind::UnknownCode,
            },
        ];
        for m in msgs {
            let wire = m.encode().expect("encode");
            assert!(wire.len() <= MAX_RENDEZVOUS_SIZE);
            assert_eq!(RendezvousMessage::decode(&wire), Some(m.clone()));
            // Trailing garbage is rejected.
            let mut longer = wire.clone();
            longer.push(0);
            assert_eq!(RendezvousMessage::decode(&longer), None);
        }
        assert_eq!(RendezvousMessage::decode(b"garbage"), None);
        assert_eq!(RendezvousMessage::decode(&[0u8; 600]), None);
    }

    #[test]
    fn invalid_messages_are_rejected() {
        // Code byte outside the alphabet.
        let bad_code = RendezvousMessage::Join {
            code: *b"ABC!23",
            client_fingerprint: [0u8; 32],
            candidates: vec![],
        };
        let wire = postcard::to_allocvec(&bad_code).expect("encode");
        assert_eq!(RendezvousMessage::decode(&wire), None);
        // Too many candidates.
        let many = RendezvousMessage::Join {
            code: SessionCode::normalize("ABC123").expect("code").to_bytes(),
            client_fingerprint: [0u8; 32],
            candidates: vec![addr("10.0.0.1:47800"); MAX_CANDIDATES + 1],
        };
        let wire = postcard::to_allocvec(&many).expect("encode");
        assert_eq!(RendezvousMessage::decode(&wire), None);
        // Port 0 candidate.
        let zero = RendezvousMessage::Register {
            code: SessionCode::normalize("ABC123").expect("code").to_bytes(),
            host_fingerprint: [0u8; 32],
            candidates: vec![addr("10.0.0.1:0")],
        };
        let wire = postcard::to_allocvec(&zero).expect("encode");
        assert_eq!(RendezvousMessage::decode(&wire), None);
    }

    #[test]
    fn code_from_random_uses_alphabet() {
        for seed in [0u32, 1, 0xdead_beef, u32::MAX] {
            let c = SessionCode::from_random(&seed.to_be_bytes());
            assert_eq!(c.as_str().len(), CODE_LEN);
            assert!(
                c.as_str()
                    .bytes()
                    .all(|b| SessionCode::ALPHABET.contains(&b))
            );
        }
        // All-zero randomness maps to the first alphabet character.
        assert_eq!(SessionCode::from_random(&[0; 4]).as_str(), "000000");
        // All-ones maps to the last one.
        assert_eq!(SessionCode::from_random(&[0xff; 4]).as_str(), "ZZZZZZ");
    }

    #[test]
    fn code_normalize_handles_typos() {
        let want = SessionCode::normalize("ABC123").expect("code");
        assert_eq!(SessionCode::normalize("abc123"), Some(want));
        assert_eq!(SessionCode::normalize(" ABC-123 "), Some(want));
        assert_eq!(SessionCode::normalize("abc 123"), Some(want));
        // Confusables: O→0, I/L→1.
        assert_eq!(
            SessionCode::normalize("o11111"),
            SessionCode::normalize("011111")
        );
        assert_eq!(
            SessionCode::normalize("L00000"),
            SessionCode::normalize("100000")
        );
        // Wrong length / foreign characters.
        assert_eq!(SessionCode::normalize("ABC12"), None);
        assert_eq!(SessionCode::normalize("ABC1234"), None);
        assert_eq!(SessionCode::normalize("ABCU23"), None); // U is not in the alphabet
        assert_eq!(SessionCode::normalize(""), None);
        assert_eq!(want.display(), "ABC-123");
        assert_eq!(want.to_string(), "ABC-123");
    }
}

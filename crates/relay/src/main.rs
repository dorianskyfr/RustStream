//! `ruststream-relay`: rendezvous + opaque QUIC forwarding server.
//!
//! Self-hostable in one command:
//!
//! ```text
//! ruststream-relay [--listen 0.0.0.0:47802]
//! ```
//!
//! (or set `RUSTSTREAM_RELAY_LISTEN`). No disk state, no accounts, no
//! telemetry. The relay learns the peers' IP addresses and the session
//! codes — that is all it can see: forwarded payloads are end-to-end
//! encrypted QUIC packets it never parses. See SECURITY.md for the full
//! statement of what running (or using) a relay exposes.
//!
//! All state lives in [`table::Table`]; this file is only the UDP shell.

mod table;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ruststream_protocol::RELAY_PORT;
use ruststream_protocol::rendezvous::{RendezvousMessage, Role};
use table::Table;
use tokio::net::UdpSocket;

const DEFAULT_TTL: Duration = Duration::from_secs(120);
const MAX_SESSIONS: usize = 1024;

fn usage() -> &'static str {
    "ruststream-relay — RustStream rendezvous relay\n\n\
     USAGE:\n    ruststream-relay [--listen IP:PORT]\n\n\
     The listen address can also come from RUSTSTREAM_RELAY_LISTEN \
     (default 0.0.0.0:47802).\n"
}

/// Token source: splitmix64 seeded from the wall clock, the pid and a
/// counter. Tokens are correlation nonces for `Bind`, not secrets — they
/// travel in clear UDP — so a fast non-cryptographic generator is fine.
struct TokenGen(AtomicU64);

impl TokenGen {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        Self(AtomicU64::new(
            nanos ^ (u64::from(std::process::id()) << 32) ^ 0x9e37_79b9_7f4a_7c15,
        ))
    }

    fn next(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        for chunk in out.chunks_mut(8) {
            let mut z = self
                .0
                .fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed)
                .wrapping_add(0x9e37_79b9_7f4a_7c15);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            chunk.copy_from_slice(&z.to_le_bytes()[..chunk.len()]);
        }
        out
    }
}

fn listen_addr() -> SocketAddr {
    let mut args = std::env::args().skip(1);
    let mut value = std::env::var("RUSTSTREAM_RELAY_LISTEN").ok();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--listen" => value = args.next(),
            "-h" | "--help" => {
                print!("{}", usage());
                std::process::exit(0);
            }
            other => {
                eprintln!("unknown argument '{other}'\n\n{}", usage());
                std::process::exit(2);
            }
        }
    }
    value
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], RELAY_PORT)))
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let addr = listen_addr();
    let socket = UdpSocket::bind(addr).await?;
    tracing::info!(%addr, ttl_secs = DEFAULT_TTL.as_secs(), "relay listening (UDP)");

    let tokens = TokenGen::new();
    let mut table = Table::new(DEFAULT_TTL, MAX_SESSIONS);
    let mut buf = vec![0u8; 65536];
    let mut forwarded: u64 = 0;
    let mut expiry = tokio::time::interval(Duration::from_secs(10));
    let mut stats = tokio::time::interval(Duration::from_secs(60));
    stats.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = expiry.tick() => {
                let dropped = table.expire(Instant::now());
                if dropped > 0 {
                    tracing::debug!(dropped, "expired idle sessions");
                }
            }
            _ = stats.tick() => {
                tracing::info!(
                    sessions = table.session_count(),
                    forwarded,
                    rate_limited = table.rate_limited,
                    oversized = table.oversized,
                    "relay stats"
                );
            }
            recv = socket.recv_from(&mut buf) => {
                let (len, from) = match recv {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::debug!(error = %e, "receive error");
                        continue;
                    }
                };
                let now = Instant::now();
                // Fast path: a datagram from a bound QUIC address is
                // opaque traffic for the other peer.
                if let Some(target) = table.forward(from, len, now) {
                    if socket.send_to(&buf[..len], target).await.is_ok() {
                        forwarded += 1;
                    }
                    continue;
                }
                let Some(msg) = RendezvousMessage::decode(&buf[..len]) else {
                    continue; // Not rendezvous traffic: dropped.
                };
                handle(&socket, &mut table, &tokens, msg, from, now).await;
            }
        }
    }
}

async fn handle(
    socket: &UdpSocket,
    table: &mut Table,
    tokens: &TokenGen,
    msg: RendezvousMessage,
    from: SocketAddr,
    now: Instant,
) {
    match msg {
        RendezvousMessage::Register {
            code,
            host_fingerprint,
            candidates,
        } => {
            let candidates: Vec<SocketAddr> =
                candidates.into_iter().map(SocketAddr::from).collect();
            match table.register(code, host_fingerprint, candidates, from, now, tokens.next()) {
                Ok(token) => {
                    tracing::debug!(code = %code_str(&code), "host registered");
                    reply(socket, RendezvousMessage::Registered { token }, from).await;
                    // A client may already be waiting (host restarted):
                    // refresh what it knows about the host.
                    if let Some(intro) = table.introduce(&code, Role::Client)
                        && let Some(client) = table.client_rendezvous(&code)
                    {
                        reply(socket, intro, client).await;
                    }
                }
                Err(kind) => reply(socket, RendezvousMessage::RelayError { kind }, from).await,
            }
        }
        RendezvousMessage::Join {
            code,
            client_fingerprint,
            candidates,
        } => {
            let candidates: Vec<SocketAddr> =
                candidates.into_iter().map(SocketAddr::from).collect();
            match table.join(&code, client_fingerprint, candidates, from, now) {
                Ok((token, intro)) => {
                    tracing::debug!(code = %code_str(&code), "client joined");
                    reply(socket, RendezvousMessage::Joined { token }, from).await;
                    reply(socket, intro, from).await;
                    if let Some(host) = table.host_rendezvous(&code)
                        && let Some(intro) = table.introduce(&code, Role::Host)
                    {
                        reply(socket, intro, host).await;
                    }
                }
                Err(kind) => reply(socket, RendezvousMessage::RelayError { kind }, from).await,
            }
        }
        RendezvousMessage::Bind { token, role } => {
            if let Some((notify, intro)) = table.bind(&token, role, from, now) {
                tracing::debug!(?role, "peer bound its QUIC address");
                reply(socket, intro, notify).await;
            }
        }
        // Messages only the relay sends; receiving them is meaningless.
        RendezvousMessage::Registered { .. }
        | RendezvousMessage::Joined { .. }
        | RendezvousMessage::Introduce { .. }
        | RendezvousMessage::RelayError { .. } => {}
    }
}

async fn reply(socket: &UdpSocket, msg: RendezvousMessage, to: SocketAddr) {
    match msg.encode() {
        Ok(data) => {
            if let Err(e) = socket.send_to(&data, to).await {
                tracing::debug!(error = %e, "rendezvous reply not sent");
            }
        }
        Err(e) => tracing::debug!(error = %e, "rendezvous reply not encoded"),
    }
}

fn code_str(code: &[u8; 6]) -> String {
    ruststream_protocol::rendezvous::SessionCode::from_bytes(*code)
        .map(|c| c.display())
        .unwrap_or_else(|| "??????".into())
}

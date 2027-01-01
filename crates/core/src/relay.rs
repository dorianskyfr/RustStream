//! Internet connectivity through a rendezvous relay (phase 5, part A).
//!
//! Peers that cannot be reached directly (NAT, no forwarded port) meet at
//! a relay — any machine running `ruststream-relay`, ideally self-hosted:
//!
//! 1. The host registers a 6-character session code and `Bind`s its QUIC
//!    socket (see [`ruststream_protocol::rendezvous`] for the wire flow).
//! 2. The client joins with the code, `Bind`s its own QUIC socket, then
//!    opens its QUIC connection *to the relay's address*: the relay
//!    forwards the packets to the host, which sees the relay as its peer.
//!    The session is unchanged — same TLS, same pairing, end-to-end
//!    encrypted; the relay only ever handles opaque packets.
//! 3. In parallel, both sides try to upgrade to a direct connection
//!    (NAT hole punching): the client connects to the host's observed
//!    public address and declared LAN candidates; the host fires a probe
//!    connection back at the client's observed address to open its own
//!    NAT mapping. If a client-initiated direct connection completes
//!    within [`PUNCH_WINDOW`], the relayed connection is closed *before*
//!    the session handshake and the direct one is used instead.
//!
//! Path selection happens entirely before the `Hello` handshake, so the
//! session code above this module never knows which path won.
//!
//! **Not yet validated on real infrastructure** (see PROGRESS.md): this
//! module's pure logic is unit-tested and the flow compiles, but no
//! rendezvous, punch or relayed session has run over real sockets yet —
//! this development VM blocks even loopback UDP.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ruststream_network::transport;
use ruststream_network::{Connection, Endpoint};
use ruststream_protocol::rendezvous::{
    MAX_RENDEZVOUS_SIZE, RelayErrorKind, RendezvousMessage, Role, SessionCode,
};
use ruststream_security::{DeviceIdentity, ServerPolicy, random_nonce};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use crate::host::HostEvent;
use crate::{CoreError, Result};

/// Time budget for the rendezvous exchange (join + introduction).
pub const RENDEZVOUS_TIMEOUT: Duration = Duration::from_secs(8);
/// How long the client keeps trying direct connections before settling
/// for the relayed path. Bounded by the host's handshake timeouts: the
/// relayed connection waits, un-handshaked, during this window.
pub const PUNCH_WINDOW: Duration = Duration::from_secs(6);
/// Delay between two direct connection attempts.
pub const ATTEMPT_INTERVAL: Duration = Duration::from_millis(1200);
/// Timeout of one direct connection attempt.
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(2500);
/// How often the host re-registers with the relay (the relay's session
/// TTL is 120 s; this leaves room for lost datagrams).
pub const REGISTER_REFRESH: Duration = Duration::from_secs(30);

/// Generates a session code from OS randomness.
pub fn generate_session_code() -> Result<SessionCode> {
    let nonce = random_nonce()?;
    let bytes: [u8; 4] = nonce[..4]
        .try_into()
        .map_err(|_| CoreError::Other("nonce too short".into()))?;
    Ok(SessionCode::from_random(&bytes))
}

/// The addresses this peer declares as candidates for a direct
/// connection: the egress interface address towards `toward` (i.e. the
/// LAN address traffic to the relay would leave from), carrying the QUIC
/// endpoint's port. Deliberately a single, honest candidate — the
/// *observed* public address learned from the relay does the rest.
pub fn local_candidates(quic: SocketAddr, toward: SocketAddr) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    if toward.ip().is_loopback() {
        out.push(SocketAddr::new(toward.ip(), quic.port()));
        return out;
    }
    let probe = std::net::UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], 0)));
    if let Ok(probe) = probe
        && probe.connect(toward).is_ok()
        && let Ok(local) = probe.local_addr()
        && !local.ip().is_unspecified()
        && !local.ip().is_loopback()
    {
        out.push(SocketAddr::new(local.ip(), quic.port()));
    }
    out
}

/// Whether two addresses plausibly sit on the same LAN: both private
/// IPv4 with the same /24, or both IPv6 with the same /64.
fn same_lan(a: SocketAddr, b: SocketAddr) -> bool {
    match (a.ip(), b.ip()) {
        (std::net::IpAddr::V4(x), std::net::IpAddr::V4(y)) => {
            x.is_private() && y.is_private() && x.octets()[..3] == y.octets()[..3]
        }
        (std::net::IpAddr::V6(x), std::net::IpAddr::V6(y)) => {
            x.segments()[..4] == y.segments()[..4]
        }
        _ => false,
    }
}

/// Orders the addresses the client should try for a direct connection:
/// the host's observed public address first (the NAT mapping the relay
/// saw), then declared candidates on our apparent LAN, then the rest.
/// Duplicates are removed, order is otherwise preserved.
pub fn order_candidates(
    observed: Option<SocketAddr>,
    declared: Vec<SocketAddr>,
    own: &[SocketAddr],
) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = Vec::new();
    let mut push = |a: SocketAddr| {
        if !out.contains(&a) {
            out.push(a);
        }
    };
    if let Some(o) = observed {
        push(o);
    }
    for c in &declared {
        if own.iter().any(|o| same_lan(*o, *c)) {
            push(*c);
        }
    }
    for c in declared {
        push(c);
    }
    out
}

/// Pure schedule of direct-connection attempts: which candidate is due
/// when, and when to give up and keep the relayed path. The async driver
/// in [`connect_via_relay`] only executes this plan.
#[derive(Debug)]
pub struct PunchPlan {
    candidates: Vec<SocketAddr>,
    next: usize,
    started: Option<Instant>,
    next_at: Option<Instant>,
}

impl PunchPlan {
    pub fn new(candidates: Vec<SocketAddr>) -> Self {
        Self {
            candidates,
            next: 0,
            started: None,
            next_at: None,
        }
    }

    pub fn start(&mut self, now: Instant) {
        self.started = Some(now);
        self.next_at = Some(now);
    }

    /// The next candidate to attempt, if one is due at `now`. Cycles
    /// through the list (first candidate first) until the window closes.
    pub fn due(&mut self, now: Instant) -> Option<SocketAddr> {
        if self.started.is_none() || self.candidates.is_empty() || self.expired(now) {
            return None;
        }
        if self.next_at.is_some_and(|t| now < t) {
            return None;
        }
        let cand = self.candidates[self.next % self.candidates.len()];
        self.next += 1;
        self.next_at = Some(now + ATTEMPT_INTERVAL);
        Some(cand)
    }

    pub fn expired(&self, now: Instant) -> bool {
        self.started
            .is_some_and(|s| now.duration_since(s) >= PUNCH_WINDOW)
    }
}

/// Which path a connection ended up using.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    /// Direct connection to this peer address (hole punching won).
    Direct(SocketAddr),
    /// Connection forwarded by the relay.
    Relayed,
}

/// Sends the one-way `Bind` datagram from the QUIC socket clone. The
/// relay never answers on this socket; failures are logged, not fatal —
/// the rendezvous exchange will simply not produce forwarding.
fn send_bind(quic_sock: &std::net::UdpSocket, relay: SocketAddr, token: [u8; 16], role: Role) {
    match (RendezvousMessage::Bind { token, role }).encode() {
        Ok(data) => {
            if let Err(e) = quic_sock.send_to(&data, relay) {
                tracing::debug!(error = %e, "relay Bind not sent");
            }
        }
        Err(e) => tracing::debug!(error = %e, "relay Bind not encoded"),
    }
}

/// Receives the next rendezvous message on `socket` (from the relay
/// only), or `None` on timeout/garbage.
async fn next_rendezvous(
    socket: &UdpSocket,
    relay: SocketAddr,
    wait: Duration,
) -> Option<RendezvousMessage> {
    let mut buf = [0u8; MAX_RENDEZVOUS_SIZE + 64];
    match timeout(wait, socket.recv_from(&mut buf)).await {
        Ok(Ok((len, from))) if from == relay => RendezvousMessage::decode(&buf[..len]),
        _ => None,
    }
}

async fn send_rendezvous(
    socket: &UdpSocket,
    relay: SocketAddr,
    msg: &RendezvousMessage,
) -> Result<()> {
    let data = msg.encode()?;
    socket.send_to(&data, relay).await?;
    Ok(())
}

/// Establishes a client connection through a relay: rendezvous, relayed
/// connection, then a bounded hole-punching window that may upgrade it
/// to a direct connection. Returns the endpoint (to keep alive), the
/// connection to run the session on, and the path that won.
pub async fn connect_via_relay(
    identity: &Arc<DeviceIdentity>,
    relay: SocketAddr,
    code: SessionCode,
    policy: ServerPolicy,
) -> Result<(Endpoint, Connection, PathKind)> {
    let (endpoint, quic_sock) = transport::client_endpoint_dual(identity)?;
    let rz = UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], 0))).await?;
    let own = local_candidates(endpoint.local_addr()?, relay);
    let join = RendezvousMessage::Join {
        code: code.to_bytes(),
        // Lets the relay recognise this device when it rejoins after a
        // reconnect (new rendezvous socket, new source address) and
        // hand its client slot back — see `Table::join`. Public
        // information; the session's authentication is unchanged.
        client_fingerprint: identity.fingerprint().0,
        candidates: own.iter().map(|a| (*a).into()).collect(),
    };

    // Rendezvous: Join until the relay answers with both the token and
    // the host introduction (the two replies may arrive in any order,
    // and UDP may drop one — re-joining is idempotent).
    let deadline = Instant::now() + RENDEZVOUS_TIMEOUT;
    let mut token: Option<[u8; 16]> = None;
    let mut intro: Option<(Option<SocketAddr>, Vec<SocketAddr>)> = None;
    while token.is_none() || intro.is_none() {
        if Instant::now() >= deadline {
            return Err(CoreError::Timeout("relay rendezvous"));
        }
        send_rendezvous(&rz, relay, &join).await?;
        match next_rendezvous(&rz, relay, Duration::from_millis(700)).await {
            Some(RendezvousMessage::Joined { token: t }) => token = Some(t),
            Some(RendezvousMessage::Introduce {
                peer_quic_addr,
                peer_candidates,
            }) => {
                intro = Some((
                    peer_quic_addr.map(SocketAddr::from),
                    peer_candidates.into_iter().map(SocketAddr::from).collect(),
                ));
            }
            Some(RendezvousMessage::RelayError { kind }) => {
                return Err(CoreError::Other(match kind {
                    RelayErrorKind::UnknownCode => {
                        "relay: unknown session code (the host is not registered, or the code expired)".into()
                    }
                    RelayErrorKind::SessionFull => {
                        "relay: another client is already joined to this session".into()
                    }
                    RelayErrorKind::CodeTaken => "relay: session code conflict".into(),
                    RelayErrorKind::RelayFull => "relay: no room for another session".into(),
                }));
            }
            _ => {}
        }
    }
    let token = token.ok_or(CoreError::Unexpected("rendezvous without token"))?;
    let (host_quic, host_candidates) =
        intro.ok_or(CoreError::Unexpected("rendezvous without introduction"))?;

    send_bind(&quic_sock, relay, token, Role::Client);

    // Relayed connection first: it always works if the relay forwards,
    // and it is the fallback if punching fails.
    let relayed = timeout(
        Duration::from_secs(10),
        transport::connect(&endpoint, relay, identity, policy),
    )
    .await
    .map_err(|_| CoreError::Timeout("connecting through the relay"))??;

    // Hole punching: bounded attempts at a direct connection.
    let candidates = order_candidates(host_quic, host_candidates, &own);
    if candidates.is_empty() {
        tracing::info!("relay path: no direct candidates, staying relayed");
        return Ok((endpoint, relayed, PathKind::Relayed));
    }
    // The host probes us back from its endpoint; refuse those connections
    // (only their packets matter — they open the host's NAT mapping).
    let probe_ep = endpoint.clone();
    let probe_task = tokio::spawn(async move {
        while let Some(incoming) = probe_ep.accept().await {
            incoming.refuse();
        }
    });
    let mut plan = PunchPlan::new(candidates);
    plan.start(Instant::now());
    let mut attempts = tokio::task::JoinSet::new();
    let direct = loop {
        while let Some(cand) = plan.due(Instant::now()) {
            let ep = endpoint.clone();
            let id = Arc::clone(identity);
            attempts.spawn(async move {
                let r = timeout(ATTEMPT_TIMEOUT, transport::connect(&ep, cand, &id, policy)).await;
                (cand, r)
            });
        }
        if plan.expired(Instant::now()) && attempts.is_empty() {
            break None;
        }
        tokio::select! {
            joined = attempts.join_next() => {
                if let Some(Ok((cand, Ok(Ok(conn))))) = joined {
                    break Some((cand, conn));
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    };
    attempts.abort_all();
    probe_task.abort();

    match direct {
        Some((addr, conn)) => {
            tracing::info!(%addr, "direct connection established (hole punching)");
            relayed.close(transport::close_code::NORMAL.into(), b"upgraded to direct");
            Ok((endpoint, conn, PathKind::Direct(addr)))
        }
        None => {
            tracing::info!("hole punching failed; staying on the relayed path");
            Ok((endpoint, relayed, PathKind::Relayed))
        }
    }
}

/// Everything [`spawn_host_registration`] needs; built by `host::start`.
#[derive(Debug)]
pub struct HostRegistration {
    pub relay: SocketAddr,
    pub code: SessionCode,
    pub endpoint: Endpoint,
    pub quic_sock: std::net::UdpSocket,
    pub fingerprint: [u8; 32],
    pub identity: Arc<DeviceIdentity>,
    pub events: mpsc::UnboundedSender<HostEvent>,
}

/// Keeps the host registered with the relay until `shutdown` flips:
/// register, bind the QUIC socket, refresh periodically, and probe back
/// at clients the relay introduces (NAT mapping opener — the probe
/// connection is closed as soon as it exists; the client's own direct
/// attempt is the one that may become the session).
pub fn spawn_host_registration(reg: HostRegistration, mut shutdown: watch::Receiver<bool>) {
    tokio::spawn(async move {
        if let Err(e) = host_registration(&reg, &mut shutdown).await {
            tracing::warn!(error = %e, "relay registration ended");
            let _ = reg.events.send(HostEvent::Warning(format!(
                "Relay registration failed: {e}"
            )));
        }
    });
}

async fn host_registration(
    reg: &HostRegistration,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<()> {
    let relay = reg.relay;
    let rz = UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], 0))).await?;
    let local = reg.endpoint.local_addr()?;
    let candidates = local_candidates(local, relay);
    let register = RendezvousMessage::Register {
        code: reg.code.to_bytes(),
        host_fingerprint: reg.fingerprint,
        candidates: candidates.iter().map(|a| (*a).into()).collect(),
    };

    // Register (with retries — UDP) and bind the QUIC socket.
    let deadline = Instant::now() + RENDEZVOUS_TIMEOUT;
    let token = loop {
        if Instant::now() >= deadline {
            return Err(CoreError::Timeout("relay registration"));
        }
        send_rendezvous(&rz, relay, &register).await?;
        match next_rendezvous(&rz, relay, Duration::from_millis(700)).await {
            Some(RendezvousMessage::Registered { token }) => break token,
            Some(RendezvousMessage::RelayError { kind }) => {
                return Err(CoreError::Other(format!(
                    "relay refused the registration: {kind:?}"
                )));
            }
            _ => {}
        }
    };
    send_bind(&reg.quic_sock, relay, token, Role::Host);
    tracing::info!(%relay, code = %reg.code, "registered with relay");
    let _ = reg.events.send(HostEvent::RelayRegistered {
        relay,
        code: reg.code,
    });

    let mut probed: Vec<SocketAddr> = Vec::new();
    let mut refresh = tokio::time::interval(REGISTER_REFRESH);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut buf = [0u8; MAX_RENDEZVOUS_SIZE + 64];
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = refresh.tick() => {
                // Refresh keeps the relay entry alive; the Registered
                // reply is consumed by the receive arm below.
                send_rendezvous(&rz, relay, &register).await?;
            }
            recv = rz.recv_from(&mut buf) => {
                let (len, from) = recv?;
                if from != relay {
                    continue;
                }
                match RendezvousMessage::decode(&buf[..len]) {
                    Some(RendezvousMessage::Introduce { peer_quic_addr: Some(addr), .. }) => {
                        let addr = SocketAddr::from(addr);
                        if !probed.contains(&addr) {
                            probed.push(addr);
                            tracing::info!(%addr, "client introduced by relay; probing back");
                            let ep = reg.endpoint.clone();
                            let id = reg.identity.clone();
                            tokio::spawn(async move {
                                // Probe only: any outcome is fine, the
                                // packets are what opens the NAT mapping.
                                if let Ok(Ok(conn)) = timeout(
                                    Duration::from_secs(4),
                                    transport::connect(&ep, addr, &id, ServerPolicy::Pairing),
                                )
                                .await
                                {
                                    conn.close(transport::close_code::NORMAL.into(), b"probe");
                                }
                            });
                        }
                    }
                    Some(RendezvousMessage::RelayError { kind }) => {
                        return Err(CoreError::Other(format!("relay error: {kind:?}")));
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &str) -> SocketAddr {
        s.parse().expect("addr")
    }

    #[test]
    fn candidates_observed_first_then_same_lan_then_rest() {
        let own = vec![a("192.168.1.10:51111")];
        let ordered = order_candidates(
            Some(a("203.0.113.9:47800")),
            vec![
                a("10.0.0.4:47800"),    // different LAN
                a("192.168.1.2:47800"), // same apparent LAN
                a("203.0.113.9:47800"), // duplicate of the observed address
            ],
            &own,
        );
        assert_eq!(
            ordered,
            vec![
                a("203.0.113.9:47800"),
                a("192.168.1.2:47800"),
                a("10.0.0.4:47800"),
            ]
        );
    }

    #[test]
    fn candidates_without_observation_or_lan() {
        let ordered = order_candidates(None, vec![a("10.0.0.4:47800")], &[]);
        assert_eq!(ordered, vec![a("10.0.0.4:47800")]);
        assert!(order_candidates(None, vec![], &[]).is_empty());
    }

    #[test]
    fn punch_plan_schedules_and_expires() {
        let t0 = Instant::now();
        let mut plan = PunchPlan::new(vec![a("203.0.113.9:47800"), a("192.168.1.2:47800")]);
        assert_eq!(plan.due(t0), None, "not started");
        plan.start(t0);
        // First attempt is due immediately, the next after the interval,
        // and the schedule cycles back to the first candidate.
        assert_eq!(plan.due(t0), Some(a("203.0.113.9:47800")));
        assert_eq!(plan.due(t0), None);
        let t1 = t0 + ATTEMPT_INTERVAL;
        assert_eq!(plan.due(t1), Some(a("192.168.1.2:47800")));
        let t2 = t1 + ATTEMPT_INTERVAL;
        assert_eq!(plan.due(t2), Some(a("203.0.113.9:47800")));
        // After the window, nothing is due anymore.
        assert!(plan.expired(t0 + PUNCH_WINDOW));
        assert_eq!(plan.due(t0 + PUNCH_WINDOW), None);
    }

    #[test]
    fn punch_plan_without_candidates_never_dues() {
        let t0 = Instant::now();
        let mut plan = PunchPlan::new(vec![]);
        plan.start(t0);
        assert_eq!(plan.due(t0), None);
        assert!(plan.expired(t0 + PUNCH_WINDOW));
    }

    #[test]
    fn session_codes_look_random_and_valid() {
        let c1 = generate_session_code().expect("code");
        let c2 = generate_session_code().expect("code");
        assert_ne!(c1, c2);
        assert_eq!(SessionCode::normalize(&c1.display()), Some(c1));
    }
}

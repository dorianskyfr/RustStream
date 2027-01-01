//! Client side: connects to a host, decodes the stream, forwards input.
//!
//! * A supervisor task runs the session attempts: when an *established*
//!   session is lost to the network, it waits out the
//!   [`crate::reconnect`] backoff and reconnects on the same plan —
//!   direct, or through the relay with the same session code — until
//!   the policy gives up, the host ends the session, a fatal error
//!   occurs, or the user disconnects. Input queued while no attempt is
//!   live is dropped (purge), and every new session starts by sending
//!   a neutral input state.
//!
//! * The async task owns the QUIC connection: datagram reassembly, control
//!   messages, statistics.
//! * `rs-client-audio` (OS thread, only when audio was negotiated) drains
//!   the audio jitter buffer through the Opus decoder into the default
//!   render device. Its failure never ends the session.
//! * `rs-client-gamepad` (OS thread) polls local gamepads and queues
//!   snapshots into the input channel; the input forwarder routes them
//!   onto the control stream (pad state is session state, not input
//!   stream traffic). Its failure never ends the session.
//! * `rs-client-decode` (OS thread) decodes frames and hands RGBA pictures to
//!   the frame callback. Its input queue is tiny (3 frames): if decoding falls
//!   behind, frames are dropped and a keyframe is requested rather than
//!   letting latency grow.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::{Duration, Instant};

pub use ruststream_codec::DecoderPreference;
use ruststream_codec::VideoDecoder;
use ruststream_network::NetError;
use ruststream_network::stream::{recv_msg, send_msg};
use ruststream_network::transport::{self, close_code};
use ruststream_protocol::video::{FrameMeta, Reassembler};
use ruststream_protocol::{
    ControlMessage, DisplayInfo, Hello, InputEvent, RejectReason, SessionParams, StreamRequest,
};
use ruststream_security::{
    Commitment, DeviceIdentity, Fingerprint, Nonce, ServerPolicy, random_nonce, sas_code,
    verify_commitment,
};
use ruststream_telemetry::{RateMeter, SessionStats, Window};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use crate::clocksync::ClockSync;
use crate::export::AudioStatsExport;
use crate::host::describe_close;
use crate::{CoreError, Result, monotonic_micros, unix_micros};

/// How the client reaches the host.
#[derive(Debug, Clone)]
pub enum ConnectPlan {
    /// Direct QUIC connection to a known address (LAN, or a forwarded
    /// port). The historical behaviour, unchanged.
    Direct(SocketAddr),
    /// Through a rendezvous relay: the client joins the host's session
    /// code at the relay, connects over the relayed path, and tries to
    /// upgrade to a direct connection by NAT hole punching
    /// (see [`crate::relay`]).
    Relay {
        relay: SocketAddr,
        code: ruststream_protocol::rendezvous::SessionCode,
    },
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Local decoder policy; does not change the stream's network protocol.
    pub decoder_preference: DecoderPreference,
    pub plan: ConnectPlan,
    pub policy: ServerPolicy,
    pub device_name: String,
    pub request: StreamRequest,
    /// When set, the supervisor writes a JSON session report (see
    /// [`crate::export`]) to this path once the session is fully over
    /// (after any reconnections). Best-effort: a write failure is only
    /// logged.
    pub session_export: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub enum ClientEvent {
    Connecting,
    /// First connection: show this code; it must match the one on the host.
    PairingCode(String),
    Connected {
        /// Actual selected backend, including MFT/GPU name for DXVA.
        decoder: String,
        host_name: String,
        host_fingerprint: Fingerprint,
        params: SessionParams,
        displays: Vec<DisplayInfo>,
        /// The host was paired during this connection (save it).
        newly_paired: bool,
    },
    SessionChanged(SessionParams),
    /// The host pointer moved (or was shown/hidden). Coordinates are
    /// normalised to `0..=ABS_MAX` over the streamed display.
    CursorMoved {
        x: u16,
        y: u16,
        visible: bool,
    },
    /// The host cursor shape changed. `rgba` is tightly packed RGBA8.
    CursorShape {
        width: u32,
        height: u32,
        hotspot_x: u32,
        hotspot_y: u32,
        rgba: Vec<u8>,
    },
    Stats(SessionStats),
    /// An established session was lost to the network; the supervisor
    /// will retry after `delay_ms`. The session is *not* over: no
    /// `Disconnected` follows unless the reconnection gives up.
    Reconnecting {
        /// 1-based attempt number within this outage.
        attempt: u32,
        delay_ms: u32,
        /// Why the previous session ended.
        reason: String,
    },
    /// A reconnection attempt succeeded; a fresh session is live
    /// (emitted immediately after [`ClientEvent::Connected`] when the
    /// session is a reconnection rather than the first connection).
    Reconnected,
    Disconnected {
        reason: String,
        error: bool,
        /// Set when the host refused the session.
        rejected: Option<RejectReason>,
    },
}

/// A decoded picture, valid only during the callback.
#[derive(Debug)]
pub struct DecodedFrame<'a> {
    pub width: u32,
    pub height: u32,
    /// RGBA8, `width * 4` bytes per row.
    pub rgba: &'a [u8],
    pub frame_id: u32,
    /// Host capture time (Unix µs, host clock).
    pub capture_timestamp_us: u64,
    /// Host capture instant on the host's monotonic clock (µs);
    /// interpretable on the client only through the clock-sync offset
    /// (see [`crate::clocksync`]).
    pub captured_at_us: u64,
    pub decode_time: Duration,
}

pub type FrameCallback = Box<dyn FnMut(DecodedFrame<'_>) + Send>;

enum Command {
    Disconnect,
    /// The local user compared the pairing codes (true = identical).
    ConfirmPairing(bool),
}

/// Handle to a running client session. Dropping it disconnects.
#[derive(Debug)]
pub struct ClientHandle {
    input_tx: mpsc::UnboundedSender<InputEvent>,
    cmd_tx: mpsc::UnboundedSender<Command>,
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disconnect => f.write_str("Disconnect"),
            Self::ConfirmPairing(ok) => write!(f, "ConfirmPairing({ok})"),
        }
    }
}

impl ClientHandle {
    /// Queues an input event (never blocks).
    pub fn send_input(&self, ev: InputEvent) {
        let _ = self.input_tx.send(ev);
    }

    /// A cloneable, thread-safe input sender (for keyboard hooks).
    pub fn input_sender(&self) -> InputSender {
        InputSender(self.input_tx.clone())
    }

    /// Answer to [`ClientEvent::PairingCode`]: `true` if the code shown on
    /// the host is identical. `false` cancels the connection.
    pub fn confirm_pairing(&self, identical: bool) {
        let _ = self.cmd_tx.send(Command::ConfirmPairing(identical));
    }

    pub fn disconnect(&self) {
        let _ = self.cmd_tx.send(Command::Disconnect);
    }
}

/// Sends input events to the session from any thread.
#[derive(Debug, Clone)]
pub struct InputSender(mpsc::UnboundedSender<InputEvent>);

impl InputSender {
    pub fn send(&self, ev: InputEvent) {
        let _ = self.0.send(ev);
    }
}

impl Drop for ClientHandle {
    fn drop(&mut self) {
        self.disconnect();
    }
}

/// Starts a client session on `rt`. Progress is reported through `events`.
///
/// The spawned task is a supervisor (see [`supervise`]): it runs one
/// session attempt after another and reconnects automatically after a
/// network loss, until a final outcome. Exactly one
/// [`ClientEvent::Disconnected`] is emitted, at the very end.
pub fn start(
    rt: &tokio::runtime::Handle,
    identity: Arc<DeviceIdentity>,
    cfg: ClientConfig,
    events: mpsc::UnboundedSender<ClientEvent>,
    on_frame: FrameCallback,
) -> ClientHandle {
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    rt.spawn(supervise(
        identity,
        cfg,
        events,
        Arc::new(Mutex::new(on_frame)),
        input_rx,
        cmd_rx,
    ));
    ClientHandle { input_tx, cmd_tx }
}

/// How one session attempt ended, as classified for the supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndKind {
    /// The local user disconnected (or dropped the handle).
    User,
    /// The host ended the session deliberately (Goodbye, clean close).
    Host,
    /// Network loss: worth an automatic reconnection attempt.
    Lost,
    /// Rejection, protocol/pairing inconsistency or a local failure:
    /// retrying would not help — or would paper over an attack signal.
    Fatal,
}

/// The classified end of one session attempt.
#[derive(Debug)]
struct SessionOutcome {
    kind: EndKind,
    reason: String,
    rejected: Option<RejectReason>,
    /// How long the session had been established (`None` if it never
    /// was). Drives the "stable session resets the backoff" rule.
    established_for: Option<Duration>,
    host_fingerprint: Option<Fingerprint>,
    /// The host was paired during this attempt: later attempts can pin
    /// it and skip the human SAS confirmation.
    newly_paired: bool,
    // Session-report material (see [`crate::export`]), when the attempt
    // got far enough to have some.
    host_name: Option<String>,
    params: Option<SessionParams>,
    final_stats: Option<SessionStats>,
    audio_stats: Option<AudioStatsExport>,
}

/// Facts a session records about itself while it runs, so that its end
/// can be classified by [`classify`]: most error paths only carry a
/// [`CoreError`], which does not say whether retrying makes sense.
#[derive(Debug, Default)]
struct SessionFacts {
    /// This attempt is a supervisor retry of a session that was already
    /// established once: a `Busy` rejection then means the host has not
    /// finished ending *our* previous session yet.
    reconnect_attempt: bool,
    connected_at: Option<Instant>,
    host_fingerprint: Option<Fingerprint>,
    newly_paired: bool,
    /// Set at the break sites that know exactly how the session ended.
    marker: Option<EndKind>,
    // Session-report material, filled in as the session progresses.
    host_name: Option<String>,
    params: Option<SessionParams>,
    last_stats: Option<SessionStats>,
    audio_stats: Option<AudioStatsExport>,
}

fn classify(result: Result<String>, facts: &SessionFacts) -> SessionOutcome {
    let base = SessionOutcome {
        kind: EndKind::Lost,
        reason: String::new(),
        rejected: None,
        established_for: facts.connected_at.map(|t| t.elapsed()),
        host_fingerprint: facts.host_fingerprint,
        newly_paired: facts.newly_paired,
        host_name: facts.host_name.clone(),
        params: facts.params,
        final_stats: facts.last_stats,
        audio_stats: facts.audio_stats,
    };
    match result {
        Ok(reason) => SessionOutcome {
            kind: facts.marker.unwrap_or(EndKind::Lost),
            reason,
            ..base
        },
        // On a reconnect attempt, the host still considers our previous
        // session alive (its QUIC idle timeout has not fired yet):
        // transient — the next attempt, a few seconds later, will find
        // the slot free. A first attempt has no previous session: the
        // host is busy with someone else, which is a plain rejection
        // and falls through to the generic arm below.
        Err(CoreError::Rejected(RejectReason::Busy)) if facts.reconnect_attempt => SessionOutcome {
            kind: EndKind::Lost,
            reason: "the host is still ending the previous session".to_string(),
            ..base
        },
        Err(CoreError::Rejected(r)) => SessionOutcome {
            kind: EndKind::Fatal,
            reason: r.to_string(),
            rejected: Some(r),
            ..base
        },
        Err(e) => SessionOutcome {
            kind: facts.marker.unwrap_or(match e {
                CoreError::Timeout(_) | CoreError::Net(_) => EndKind::Lost,
                _ => EndKind::Fatal,
            }),
            reason: e.to_string(),
            ..base
        },
    }
}

/// The supervisor loop behind [`start`]: session attempts, input/cmd
/// pumps, and the reconnection policy.
///
/// Input and commands from the [`ClientHandle`] land on persistent
/// channels; two pump tasks forward them to whichever attempt is
/// currently running. Between attempts the slots are empty and input
/// is *dropped* — the purge that keeps a key pressed before a drop
/// from firing on the host after the reconnect (the host also releases
/// everything on its side when a session ends).
async fn supervise(
    identity: Arc<DeviceIdentity>,
    mut cfg: ClientConfig,
    events: mpsc::UnboundedSender<ClientEvent>,
    on_frame: Arc<Mutex<FrameCallback>>,
    input_rx: mpsc::UnboundedReceiver<InputEvent>,
    cmd_rx: mpsc::UnboundedReceiver<Command>,
) {
    let attempt_input: Arc<Mutex<Option<mpsc::UnboundedSender<InputEvent>>>> =
        Arc::new(Mutex::new(None));
    let attempt_cmd: Arc<Mutex<Option<mpsc::UnboundedSender<Command>>>> =
        Arc::new(Mutex::new(None));
    let (cancel_tx, cancel_rx) = watch::channel(false);

    let input_pump = {
        let attempt_input = attempt_input.clone();
        let mut input_rx = input_rx;
        tokio::spawn(async move {
            while let Some(ev) = input_rx.recv().await {
                let target = attempt_input.lock().ok().and_then(|s| s.clone());
                if let Some(tx) = target {
                    let _ = tx.send(ev);
                }
                // No live attempt: dropped on purpose (purge).
            }
        })
    };
    let cmd_pump = {
        let attempt_cmd = attempt_cmd.clone();
        let mut cmd_rx = cmd_rx;
        tokio::spawn(async move {
            loop {
                match cmd_rx.recv().await {
                    Some(Command::Disconnect) => {
                        // Forward first, so the running attempt can
                        // say Goodbye; then record the cancellation.
                        let target = attempt_cmd.lock().ok().and_then(|s| s.clone());
                        if let Some(tx) = target {
                            let _ = tx.send(Command::Disconnect);
                        }
                        let _ = cancel_tx.send(true);
                        break;
                    }
                    Some(cmd) => {
                        let target = attempt_cmd.lock().ok().and_then(|s| s.clone());
                        if let Some(tx) = target {
                            let _ = tx.send(cmd);
                        }
                    }
                    // The handle is gone: same as a disconnect.
                    None => {
                        let _ = cancel_tx.send(true);
                        break;
                    }
                }
            }
        })
    };

    let seed = random_nonce()
        .map(|n| u64::from_be_bytes(n[..8].try_into().unwrap_or([0; 8])))
        .unwrap_or_else(|_| unix_micros());
    let mut tracker = crate::reconnect::ReconnectTracker::new(seed);
    let mut ever_connected = false;
    let mut reconnect_attempt = false;

    // Session-report accumulation (see `crate::export`): the latest
    // facts of every attempt are kept, so the report describes the
    // last established session plus every reconnection on the way.
    let export_started = Instant::now();
    let export_started_unix_ms = unix_micros() / 1000;
    let mut export_events: Vec<crate::export::ExportEvent> = Vec::new();
    let mut export_reconnections: u32 = 0;
    let mut export_host_name: Option<String> = None;
    let mut export_host_fingerprint: Option<Fingerprint> = None;
    let mut export_params: Option<SessionParams> = None;
    let mut export_stats: Option<SessionStats> = None;
    let mut export_audio: Option<AudioStatsExport> = None;
    let export_at = |events: &mut Vec<crate::export::ExportEvent>, kind: &str, detail: String| {
        events.push(crate::export::ExportEvent {
            at_ms: u64::try_from(export_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            kind: kind.to_string(),
            detail,
        });
    };

    let (reason, error, rejected) = loop {
        let (a_input_tx, a_input_rx) = mpsc::unbounded_channel();
        let (a_cmd_tx, a_cmd_rx) = mpsc::unbounded_channel();
        if let Ok(mut s) = attempt_input.lock() {
            *s = Some(a_input_tx.clone());
        }
        if let Ok(mut s) = attempt_cmd.lock() {
            *s = Some(a_cmd_tx);
        }
        let out = session(
            identity.clone(),
            cfg.clone(),
            events.clone(),
            on_frame.clone(),
            a_input_rx,
            a_cmd_rx,
            InputSender(a_input_tx),
            reconnect_attempt,
        )
        .await;
        // The attempt is over: purge whatever input is still queued
        // for it by emptying the slots (the channels die with it).
        if let Ok(mut s) = attempt_input.lock() {
            *s = None;
        }
        if let Ok(mut s) = attempt_cmd.lock() {
            *s = None;
        }

        if out.established_for.is_some() {
            ever_connected = true;
            export_at(
                &mut export_events,
                if reconnect_attempt {
                    "reconnected"
                } else {
                    "connected"
                },
                out.host_name.clone().unwrap_or_default(),
            );
            if reconnect_attempt {
                export_reconnections = export_reconnections.saturating_add(1);
            }
        }
        if out.host_name.is_some() {
            export_host_name = out.host_name.clone();
        }
        if out.host_fingerprint.is_some() {
            export_host_fingerprint = out.host_fingerprint;
        }
        if out.params.is_some() {
            export_params = out.params;
        }
        if out.final_stats.is_some() {
            export_stats = out.final_stats;
        }
        if out.audio_stats.is_some() {
            export_audio = out.audio_stats;
        }
        // A device paired during this attempt is pinned for the next
        // ones: the host trusts it, so reconnection needs no human SAS
        // confirmation on either side. (Without this, the still-active
        // `Pairing` policy would ask both users to compare codes again
        // after every drop.)
        if out.newly_paired
            && let Some(fp) = out.host_fingerprint
        {
            cfg.policy = ServerPolicy::Pinned(fp);
        }

        match out.kind {
            EndKind::User | EndKind::Host => break (out.reason, false, None),
            EndKind::Fatal => break (out.reason, true, out.rejected),
            EndKind::Lost => {
                if !ever_connected {
                    // The first connection never came up: historical
                    // behaviour — report promptly instead of retrying
                    // for minutes against a host that may not exist.
                    break (out.reason, true, None);
                }
                if *cancel_rx.borrow() {
                    break ("disconnected".to_string(), false, None);
                }
                tracker.note_session_end(Instant::now(), out.established_for);
                let Some((attempt, delay)) = tracker.next_attempt(Instant::now()) else {
                    break (
                        format!("{} (reconnection gave up after 5 minutes)", out.reason),
                        true,
                        None,
                    );
                };
                tracing::info!(
                    attempt,
                    delay_ms = delay.as_millis(),
                    reason = %out.reason,
                    "connection lost; scheduling reconnection"
                );
                let _ = events.send(ClientEvent::Reconnecting {
                    attempt,
                    delay_ms: u32::try_from(delay.as_millis()).unwrap_or(u32::MAX),
                    reason: out.reason.clone(),
                });
                export_at(
                    &mut export_events,
                    "reconnecting",
                    format!("attempt {attempt}: {}", out.reason),
                );
                reconnect_attempt = true;
                // Interruptible backoff: a user disconnect aborts the
                // wait instead of being noticed only afterwards.
                let mut cancel = cancel_rx.clone();
                let cancelled = tokio::select! {
                    () = tokio::time::sleep(delay) => false,
                    () = async {
                        while !*cancel.borrow() && cancel.changed().await.is_ok() {}
                    } => true,
                };
                if cancelled || *cancel_rx.borrow() {
                    break ("disconnected".to_string(), false, None);
                }
            }
        }
    };

    export_at(&mut export_events, "disconnected", reason.clone());
    if let Some(path) = &cfg.session_export {
        let export = crate::export::SessionExport {
            format_version: crate::export::EXPORT_FORMAT_VERSION,
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            protocol_version: ruststream_protocol::PROTOCOL_VERSION,
            client_device: cfg.device_name.clone(),
            host_name: export_host_name,
            host_fingerprint: export_host_fingerprint.map(|fp| fp.to_hex()),
            path: match cfg.plan {
                ConnectPlan::Direct(_) => "direct",
                ConnectPlan::Relay { .. } => "relay",
            }
            .to_string(),
            started_unix_ms: export_started_unix_ms,
            duration_ms: u64::try_from(export_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            end_reason: reason.clone(),
            session: export_params,
            stats: export_stats,
            estimated_display_latency_us: export_stats
                .map(|s| s.estimated_display_latency_us)
                .filter(|s| s.count > 0),
            audio: export_audio,
            reconnections: export_reconnections,
            events: export_events,
        };
        match export.write_json(path) {
            Ok(()) => tracing::info!(path = %path.display(), "session export written"),
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "cannot write session export")
            }
        }
    }

    input_pump.abort();
    cmd_pump.abort();
    tracing::info!(%reason, error, "client session ended");
    let _ = events.send(ClientEvent::Disconnected {
        reason,
        error,
        rejected,
    });
}

#[derive(Debug)]
struct EncodedFrame {
    meta: FrameMeta,
    data: Vec<u8>,
}

#[derive(Debug)]
struct StatsState {
    width: u32,
    height: u32,
    decode: Window,
    end_to_end: Window,
    /// Estimated capture → presentation latency (µs), from the frame's
    /// monotonic capture stamp and [`StatsState::clock_offset_us`].
    display_latency: Window,
    /// Latest clock-sync estimate: host monotonic → client monotonic
    /// offset (µs). `None` until the first accepted sync exchange.
    clock_offset_us: Option<i64>,
    decoded: RateMeter,
    frames_decoded: u32,
}

/// One session attempt: runs [`session_flow`] and classifies how it
/// ended for the supervisor.
#[allow(clippy::too_many_arguments)]
async fn session(
    identity: Arc<DeviceIdentity>,
    cfg: ClientConfig,
    events: mpsc::UnboundedSender<ClientEvent>,
    on_frame: Arc<Mutex<FrameCallback>>,
    input_rx: mpsc::UnboundedReceiver<InputEvent>,
    cmd_rx: mpsc::UnboundedReceiver<Command>,
    input_sender: InputSender,
    reconnect_attempt: bool,
) -> SessionOutcome {
    let mut facts = SessionFacts {
        reconnect_attempt,
        ..SessionFacts::default()
    };
    let result = session_flow(
        identity,
        cfg,
        events,
        on_frame,
        input_rx,
        cmd_rx,
        input_sender,
        &mut facts,
        reconnect_attempt,
    )
    .await;
    classify(result, &facts)
}

#[allow(clippy::too_many_lines)]
#[allow(clippy::too_many_arguments)]
async fn session_flow(
    identity: Arc<DeviceIdentity>,
    cfg: ClientConfig,
    events: mpsc::UnboundedSender<ClientEvent>,
    on_frame: Arc<Mutex<FrameCallback>>,
    mut input_rx: mpsc::UnboundedReceiver<InputEvent>,
    mut cmd_rx: mpsc::UnboundedReceiver<Command>,
    input_sender: InputSender,
    facts: &mut SessionFacts,
    reconnect_attempt: bool,
) -> Result<String> {
    let _ = events.send(ClientEvent::Connecting);
    let (endpoint, conn) = match cfg.plan {
        ConnectPlan::Direct(address) => {
            let endpoint = transport::client_endpoint()?;
            let conn = tokio::select! {
                r = timeout(Duration::from_secs(10), transport::connect(&endpoint, address, &identity, cfg.policy)) => {
                    r.map_err(|_| CoreError::Timeout("connecting to host"))??
                }
                _ = cmd_rx.recv() => {
                    facts.marker = Some(EndKind::User);
                    return Ok("cancelled".into());
                }
            };
            (endpoint, conn)
        }
        ConnectPlan::Relay { relay, code } => {
            // Rendezvous + punching can take a while; run it as a task so
            // a local cancel aborts it cleanly.
            let id = identity.clone();
            let mut task = tokio::spawn(async move {
                crate::relay::connect_via_relay(&id, relay, code, cfg.policy).await
            });
            let (endpoint, conn, path) = tokio::select! {
                r = &mut task => match r {
                    Ok(Ok(v)) => v,
                    Ok(Err(e)) => {
                        // Relay unreachable, code unknown for now, …
                        // a network-side failure: worth retrying when
                        // this attempt is a reconnection.
                        facts.marker = Some(EndKind::Lost);
                        return Err(e);
                    }
                    Err(e) => {
                        facts.marker = Some(EndKind::Lost);
                        return Err(CoreError::Other(format!(
                            "relay connection task failed: {e}"
                        )));
                    }
                },
                _ = cmd_rx.recv() => {
                    task.abort();
                    facts.marker = Some(EndKind::User);
                    return Ok("cancelled".into());
                }
            };
            tracing::info!(?path, "relay connection established");
            (endpoint, conn)
        }
    };
    let host_fp = transport::peer_fingerprint(&conn)?;
    let (mut send, mut recv) = conn.open_bi().await.map_err(NetError::from)?;
    let pairing_mode = cfg.policy == ServerPolicy::Pairing;
    let hello = Hello::new(cfg.device_name.clone(), cfg.request.clone(), pairing_mode);
    send_msg(&mut send, &ControlMessage::Hello(hello)).await?;

    // Control reader: messages are consumed through a channel so that every
    // `select!` below is cancel-safe.
    let (in_tx, mut in_rx) = mpsc::channel::<ControlMessage>(32);
    let reader = tokio::spawn(async move {
        let mut scratch = Vec::new();
        while let Ok(Some(m)) = recv_msg::<ControlMessage>(&mut recv, &mut scratch).await {
            if m.validate().is_err() || in_tx.send(m).await.is_err() {
                break;
            }
        }
    });

    // Handshake. In pairing mode the host must run the pairing ceremony and
    // the local user must confirm that both screens show the same code;
    // nothing is displayed or sent before that.
    let mut code_shown = false;
    let mut confirmed = !pairing_mode;
    let mut pairing: Option<(Commitment, Nonce)> = None;
    let mut welcome: Option<(String, SessionParams, Vec<DisplayInfo>)> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(150);
    let handshake: Result<(String, SessionParams, Vec<DisplayInfo>)> = loop {
        if confirmed && let Some(w) = welcome.take() {
            break Ok(w);
        }
        tokio::select! {
            m = in_rx.recv() => match m {
                Some(ControlMessage::PairingRequired { commitment }) => {
                    if pairing.is_some() {
                        break Err(CoreError::Unexpected("repeated pairing request"));
                    }
                    let nonce = random_nonce()?;
                    pairing = Some((commitment, nonce));
                    if let Err(e) = send_msg(&mut send, &ControlMessage::PairingNonce { nonce }).await {
                        break Err(e.into());
                    }
                }
                Some(ControlMessage::PairingReveal { nonce: host_nonce }) => {
                    let Some((commitment, client_nonce)) = pairing else {
                        break Err(CoreError::Unexpected("pairing reveal without commitment"));
                    };
                    if code_shown || !verify_commitment(&commitment, &host_fp, &host_nonce) {
                        break Err(CoreError::Unexpected(
                            "the host's pairing data is inconsistent (possible attack)",
                        ));
                    }
                    code_shown = true;
                    let code = sas_code(&identity.fingerprint(), &host_fp, &client_nonce, &host_nonce);
                    let _ = events.send(ClientEvent::PairingCode(code));
                }
                Some(ControlMessage::Welcome { host_name, session, displays }) => {
                    if pairing_mode && !code_shown {
                        break Err(CoreError::Unexpected(
                            "the host skipped the pairing verification",
                        ));
                    }
                    welcome = Some((host_name, session, displays));
                }
                Some(ControlMessage::Rejected { reason }) => break Err(CoreError::Rejected(reason)),
                Some(_) => break Err(CoreError::Unexpected("message during handshake")),
                None => break Err(CoreError::Unexpected("host closed the control stream")),
            },
            c = cmd_rx.recv() => match c {
                Some(Command::ConfirmPairing(true)) if code_shown => confirmed = true,
                Some(Command::ConfirmPairing(true)) => {}
                Some(Command::ConfirmPairing(false) | Command::Disconnect) | None => {
                    reader.abort();
                    conn.close(close_code::NORMAL.into(), b"cancelled");
                    facts.marker = Some(EndKind::User);
                    return Ok("cancelled".into());
                }
            },
            _ = tokio::time::sleep_until(deadline) => break Err(CoreError::Timeout("waiting for the host")),
        }
    };
    let (host_name, params, displays) = match handshake {
        Ok(w) => w,
        Err(e) => {
            reader.abort();
            conn.close(close_code::PROTOCOL_ERROR.into(), b"handshake failed");
            return Err(e);
        }
    };
    let preference = cfg.decoder_preference;
    let decoder_result =
        tokio::task::spawn_blocking(move || ruststream_codec::create_decoder(preference))
            .await
            .map_err(|e| CoreError::Other(e.to_string()))
            .and_then(|r| r.map_err(CoreError::from));
    let video_decoder = match decoder_result {
        Ok(decoder) => decoder,
        Err(error) => {
            reader.abort();
            conn.close(close_code::NORMAL.into(), b"decoder unavailable");
            return Err(error);
        }
    };
    let decoder_name = video_decoder.name().into_owned();
    let newly_paired = code_shown;
    facts.connected_at = Some(Instant::now());
    facts.host_fingerprint = Some(host_fp);
    facts.newly_paired = newly_paired;
    facts.host_name = Some(host_name.clone());
    facts.params = Some(params);
    let _ = events.send(ClientEvent::Connected {
        decoder: decoder_name,
        host_name,
        host_fingerprint: host_fp,
        params,
        displays,
        newly_paired,
    });
    if reconnect_attempt {
        let _ = events.send(ClientEvent::Reconnected);
    }

    // Control writer / reader. The channel is created before the input
    // forwarder because gamepad events queued on the input channel are
    // routed through it (see below).
    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let writer = tokio::spawn(async move {
        while let Some(m) = ctl_rx.recv().await {
            if send_msg(&mut send, &m).await.is_err() {
                break;
            }
        }
        let _ = send.finish();
    });
    // Input forwarder. Gamepad snapshots arrive on this same channel
    // (queued by the UI and by the gamepad thread through
    // `ClientHandle::send_input`) but are *not* input-stream traffic:
    // they are translated to control messages here, so the host applies
    // them through its control dispatch and they never reach the input
    // injector.
    let mut uni = conn.open_uni().await.map_err(NetError::from)?;
    let input_task = {
        let ctl_tx = ctl_tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = input_rx.recv().await {
                match ev {
                    InputEvent::GamepadState(s) => {
                        let _ = ctl_tx.send(ControlMessage::GamepadState(s));
                    }
                    InputEvent::GamepadRemoved { slot } => {
                        let _ = ctl_tx.send(ControlMessage::GamepadRemoved { slot });
                    }
                    ev => {
                        if send_msg(&mut uni, &ev).await.is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = uni.finish();
        })
    };
    // Start from a neutral input state: whatever was held when a
    // previous session dropped must not fire on the host after a
    // reconnect. The host also releases everything on its side when a
    // session ends, so this is a belt-and-braces first message — the
    // channel is FIFO, so it precedes any user input of this session.
    // (Gamepads need no equivalent: they only ever send complete
    // snapshots, refreshed by the gamepad thread's policy.)
    input_sender.send(InputEvent::ReleaseAll);
    // Decoder thread.
    let stats = Arc::new(Mutex::new(StatsState {
        width: params.width,
        height: params.height,
        decode: Window::new(600),
        end_to_end: Window::new(600),
        display_latency: Window::new(300),
        clock_offset_us: None,
        decoded: RateMeter::new(Duration::from_secs(1)),
        frames_decoded: 0,
    }));
    let decode_failed = Arc::new(AtomicBool::new(false));
    let (dec_tx, dec_rx) = std_mpsc::sync_channel::<EncodedFrame>(3);
    let decoder = {
        let stats = stats.clone();
        let failed = decode_failed.clone();
        std::thread::Builder::new()
            .name("rs-client-decode".into())
            .spawn(move || decoder_loop(video_decoder, dec_rx, on_frame, stats, failed))?
    };

    // Audio (negotiated only): incoming datagrams land in the jitter
    // buffer; the playback thread drains it. Spawning is best-effort —
    // a failure is logged and the session continues silently.
    let audio_stop = Arc::new(AtomicBool::new(false));
    let audio_jitter = Arc::new(Mutex::new(ruststream_audio::jitter::JitterBuffer::default()));
    let audio = if params.audio {
        let jitter = audio_jitter.clone();
        let stop = audio_stop.clone();
        match std::thread::Builder::new()
            .name("rs-client-audio".into())
            .spawn(move || audio_playback_loop(jitter, stop))
        {
            Ok(h) => Some(h),
            Err(e) => {
                tracing::warn!(error = %e, "cannot spawn audio playback thread; session continues without audio");
                None
            }
        }
    } else {
        None
    };

    // Gamepads: polled on their own thread, forwarded through the input
    // channel like every other local input source. Best-effort — no pad
    // (or no gamepad support at all) is a normal situation.
    let gamepad_stop = Arc::new(AtomicBool::new(false));
    let gamepad = crate::gamepad::spawn_gamepad_thread(input_sender, gamepad_stop.clone());

    // Clock synchronisation (see `crate::clocksync`): a burst of 3
    // exchanges right away, then a fresh burst every 60 s — the two
    // monotonic clocks drift independently, so the offset is only ever
    // an estimate, refreshed rather than trusted forever.
    let mut clock_sync = ClockSync::new();
    let mut sync_pending: Option<(u64, Instant)> = None;
    let mut sync_burst_left: u8 = 3;
    let mut sync_due = tokio::time::Instant::now();

    let mut reasm = Reassembler::new(4);
    let mut awaiting_key = true;
    let mut last_key_request: Option<Instant> = None;
    let mut frames_dropped: u64 = 0;
    let mut bytes = RateMeter::new(Duration::from_secs(1));
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    /// Requests an IDR frame, at most every 250 ms (the request itself is
    /// reliable; repeating covers a lost keyframe).
    fn request_key(last: &mut Option<Instant>, tx: &mpsc::UnboundedSender<ControlMessage>) {
        if last.is_none_or(|t| t.elapsed() > Duration::from_millis(250)) {
            *last = Some(Instant::now());
            let _ = tx.send(ControlMessage::RequestKeyframe);
        }
    }

    let reason = loop {
        tokio::select! {
            d = conn.read_datagram() => {
                let d = match d {
                    Ok(d) => d,
                    Err(e) => {
                        // A clean application close is the host ending
                        // the session; anything else (timeout, reset,
                        // transport failure) is a network loss.
                        facts.marker = Some(
                            if matches!(e, quinn::ConnectionError::ApplicationClosed(_)) {
                                EndKind::Host
                            } else {
                                EndKind::Lost
                            },
                        );
                        break describe_close(&e);
                    }
                };
                bytes.record(Instant::now(), d.len() as u64);
                if decode_failed.swap(false, Ordering::AcqRel) {
                    awaiting_key = true;
                    request_key(&mut last_key_request, &ctl_tx);
                }
                // Datagrams are dispatched on their kind byte *before* the
                // video reassembler, which rejects unknown kinds.
                if d.first().copied() == Some(ruststream_protocol::audio::KIND_AUDIO) {
                    match ruststream_protocol::audio::AudioFrame::parse(&d) {
                        Ok(f) => {
                            if let Ok(mut jb) = audio_jitter.lock() {
                                jb.push(f.seq, f.payload.to_vec());
                            }
                        }
                        Err(e) => tracing::debug!(error = %e, "malformed audio datagram"),
                    }
                    continue;
                }
                if d.first().copied() == Some(ruststream_protocol::cursor::KIND_CURSOR) {
                    match ruststream_protocol::cursor::CursorPosition::parse(&d) {
                        Ok(p) => {
                            let _ = events.send(ClientEvent::CursorMoved {
                                x: p.x,
                                y: p.y,
                                visible: p.visible,
                            });
                        }
                        Err(e) => tracing::debug!(error = %e, "malformed cursor datagram"),
                    }
                    continue;
                }
                match reasm.push(d) {
                    Ok(Some(f)) => {
                        if f.lost_before > 0 && !f.meta.keyframe {
                            awaiting_key = true;
                        }
                        if awaiting_key && !f.meta.keyframe {
                            frames_dropped += 1;
                            request_key(&mut last_key_request, &ctl_tx);
                            continue;
                        }
                        awaiting_key = false;
                        let frame = EncodedFrame { meta: f.meta, data: f.data.to_vec() };
                        match dec_tx.try_send(frame) {
                            Ok(()) => {}
                            Err(std_mpsc::TrySendError::Full(_)) => {
                                frames_dropped += 1;
                                awaiting_key = true;
                                request_key(&mut last_key_request, &ctl_tx);
                            }
                            Err(std_mpsc::TrySendError::Disconnected(_)) => {
                                facts.marker = Some(EndKind::Fatal);
                                break "decoder stopped".to_string();
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(e) => tracing::debug!(error = %e, "malformed datagram"),
                }
            }
            m = in_rx.recv() => match m {
                Some(ControlMessage::SessionChanged(p)) => {
                    if let Ok(mut s) = stats.lock() {
                        s.width = p.width;
                        s.height = p.height;
                    }
                    let _ = events.send(ClientEvent::SessionChanged(p));
                }
                Some(ControlMessage::CursorShape { width, height, hotspot_x, hotspot_y, rgba }) => {
                    let _ = events.send(ClientEvent::CursorShape {
                        width,
                        height,
                        hotspot_x,
                        hotspot_y,
                        rgba,
                    });
                }
                Some(ControlMessage::Ping { nonce }) => {
                    let _ = ctl_tx.send(ControlMessage::Pong { nonce });
                }
                Some(ControlMessage::TimeSyncResponse { client_send_us, host_recv_us, host_send_us }) => {
                    if sync_pending.is_some_and(|(t0, _)| t0 == client_send_us) {
                        sync_pending = None;
                        let t3 = monotonic_micros();
                        if let Some(est) = clock_sync.observe(client_send_us, host_recv_us, host_send_us, t3) {
                            if let Ok(mut s) = stats.lock() {
                                s.clock_offset_us = Some(est.offset_us);
                            }
                            tracing::debug!(
                                offset_us = est.offset_us,
                                rtt_us = est.rtt_us,
                                samples = est.samples,
                                "clock sync estimate updated"
                            );
                        }
                    }
                }
                Some(ControlMessage::Goodbye { reason }) => {
                    facts.marker = Some(EndKind::Host);
                    break format!("host: {reason}");
                }
                Some(_) => {}
                None => break "control stream closed".to_string(),
            },
            c = cmd_rx.recv() => match c {
                Some(Command::ConfirmPairing(_)) => {}
                Some(Command::Disconnect) | None => {
                    let _ = ctl_tx.send(ControlMessage::Goodbye { reason: "disconnected".into() });
                    facts.marker = Some(EndKind::User);
                    break "disconnected".to_string();
                }
            },
            _ = tokio::time::sleep_until(sync_due) => {
                // A request whose answer never arrived must not block
                // the schedule forever: drop it after 5 s and move on.
                if sync_pending.is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(5)) {
                    sync_pending = None;
                }
                if sync_pending.is_none() {
                    let t0 = monotonic_micros();
                    sync_pending = Some((t0, Instant::now()));
                    let _ = ctl_tx.send(ControlMessage::TimeSyncRequest { client_send_us: t0 });
                }
                if sync_burst_left > 1 {
                    sync_burst_left -= 1;
                    sync_due = tokio::time::Instant::now() + Duration::from_millis(120);
                } else {
                    sync_burst_left = 3;
                    sync_due = tokio::time::Instant::now() + Duration::from_secs(60);
                }
            }
            _ = tick.tick() => {
                // Recovery must not depend on incoming video: if the keyframe
                // itself was lost and the host screen is static, nothing else
                // would ever arrive.
                if awaiting_key {
                    request_key(&mut last_key_request, &ctl_tx);
                }
                let now = Instant::now();
                let link = transport::link_stats(&conn);
                let reasm_stats = reasm.stats();
                let snapshot = stats.lock().ok().map(|mut s| {
                    let decode = s.decode.summary();
                    let e2e = s.end_to_end.summary();
                    let latency = s.display_latency.summary();
                    let fps = s.decoded.rate(now);
                    let decoded = s.frames_decoded;
                    (s.width, s.height, decode, e2e, latency, fps, decoded)
                });
                if let Some((width, height, decode_us, end_to_end_us, latency, fps, decoded)) = snapshot {
                    let snapshot_stats = SessionStats {
                        width,
                        height,
                        fps,
                        bitrate_mbps: bytes.bitrate(now) / 1e6,
                        rtt_ms: link.rtt.as_secs_f64() * 1000.0,
                        lost_packets: link.lost_packets,
                        frames_dropped: frames_dropped + reasm_stats.frames_incomplete,
                        decode_us,
                        encode_us: Default::default(),
                        end_to_end_us,
                        estimated_display_latency_us: latency,
                    };
                    facts.last_stats = Some(snapshot_stats);
                    let _ = events.send(ClientEvent::Stats(snapshot_stats));
                    let _ = ctl_tx.send(ControlMessage::ClientReport {
                        frames_decoded: decoded,
                        frames_dropped: u32::try_from(frames_dropped).unwrap_or(u32::MAX),
                        decode_us_p50: u32::try_from(decode_us.p50).unwrap_or(u32::MAX),
                        display_latency_us_p50: (latency.count > 0)
                            .then(|| u32::try_from(latency.p50).unwrap_or(u32::MAX)),
                    });
                }
            }
        }
    };

    drop(dec_tx);
    drop(ctl_tx);
    gamepad_stop.store(true, Ordering::Release);
    if let Some(gamepad) = gamepad {
        let _ = tokio::task::spawn_blocking(move || gamepad.join()).await;
    }
    let _ = timeout(Duration::from_millis(200), writer).await;
    input_task.abort();
    reader.abort();
    conn.close(close_code::NORMAL.into(), reason.as_bytes());
    let _ = timeout(Duration::from_secs(1), endpoint.wait_idle()).await;
    let _ = tokio::task::spawn_blocking(move || decoder.join()).await;
    audio_stop.store(true, Ordering::Release);
    if let Some(audio) = audio {
        let _ = tokio::task::spawn_blocking(move || audio.join()).await;
        if let Ok(jb) = audio_jitter.lock() {
            let s = jb.stats();
            tracing::info!(
                received = s.received,
                played = s.played,
                lost = s.lost,
                late = s.late,
                duplicates = s.duplicates,
                "audio session stats"
            );
            facts.audio_stats = Some(AudioStatsExport {
                received: s.received,
                played: s.played,
                lost: s.lost,
                late: s.late,
                duplicates: s.duplicates,
            });
        }
    }
    Ok(reason)
}

/// Plays the negotiated audio stream: drains the jitter buffer
/// through the Opus decoder — PLC on a gap, silence when the buffer is
/// empty — into the default render device (see `ruststream_audio`).
/// Runs on the `rs-client-audio` thread; any failure only ends this
/// thread, with a warning.
fn audio_playback_loop(
    jitter: Arc<Mutex<ruststream_audio::jitter::JitterBuffer>>,
    stop: Arc<AtomicBool>,
) {
    use ruststream_audio::jitter::Pop;

    let mut decoder = match ruststream_audio::codec::OpusDecoder::new() {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(error = %e, "audio decoder unavailable; session continues without audio");
            return;
        }
    };
    let result = ruststream_audio::run_playback(&stop, |out| {
        let pop = jitter.lock().map(|mut jb| jb.pop()).unwrap_or(Pop::Empty);
        let frame = match pop {
            Pop::Frame(packet) => match decoder.decode(&packet) {
                Ok(f) => Some(*f),
                Err(e) => {
                    tracing::debug!(error = %e, "audio decode failed; concealing instead");
                    decoder.conceal().ok().copied()
                }
            },
            Pop::Conceal => decoder.conceal().ok().copied(),
            Pop::Empty => None,
        };
        match frame {
            Some(f) => out.copy_from_slice(&f),
            None => out.fill(0.0),
        }
    });
    if let Err(e) = result {
        tracing::warn!(error = %e, "audio playback ended; session continues without audio");
    }
}

fn decoder_loop(
    mut decoder: Box<dyn VideoDecoder>,
    rx: std_mpsc::Receiver<EncodedFrame>,
    on_frame: Arc<Mutex<FrameCallback>>,
    stats: Arc<Mutex<StatsState>>,
    failed: Arc<AtomicBool>,
) {
    tracing::info!(decoder = %decoder.name(), "decoder ready");
    let mut rgba = Vec::new();
    while let Ok(f) = rx.recv() {
        let t0 = Instant::now();
        match decoder.decode(&f.data, &mut rgba) {
            Ok(Some((width, height))) => {
                let decode_time = t0.elapsed();
                // The callback is shared with the supervisor so it can
                // outlive individual attempts; only this thread calls
                // it, so the lock is never contended.
                if let Ok(mut cb) = on_frame.lock() {
                    cb(DecodedFrame {
                        width,
                        height,
                        rgba: &rgba,
                        frame_id: f.meta.frame_id,
                        capture_timestamp_us: f.meta.timestamp_us,
                        captured_at_us: f.meta.captured_at_us,
                        decode_time,
                    });
                }
                if let Ok(mut s) = stats.lock() {
                    s.decode.record_duration(decode_time);
                    s.end_to_end
                        .record(unix_micros().saturating_sub(f.meta.timestamp_us));
                    // Estimated display latency: the frame has just
                    // been presented (the callback above is the
                    // presentation), so its age is "now" on our
                    // monotonic clock minus the capture instant
                    // translated by the sync offset. Negative or
                    // absurd ages mean the estimate is off (drift,
                    // rejected sync); they are dropped, not recorded.
                    if let Some(offset) = s.clock_offset_us {
                        let captured_on_client =
                            i128::from(f.meta.captured_at_us) + i128::from(offset);
                        let age = i128::from(monotonic_micros()) - captured_on_client;
                        if let Ok(age) = u64::try_from(age)
                            && age <= 5_000_000
                        {
                            s.display_latency.record(age);
                        }
                    }
                    s.decoded.record(Instant::now(), 0);
                    s.frames_decoded = s.frames_decoded.wrapping_add(1);
                    s.width = width;
                    s.height = height;
                }
            }
            Ok(None) => {}
            Err(e) => {
                tracing::debug!(error = %e, "decode error, requesting keyframe");
                failed.store(true, Ordering::Release);
            }
        }
    }
}

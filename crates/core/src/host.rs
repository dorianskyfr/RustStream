//! Host side: accepts authenticated clients and streams the desktop.
//!
//! Threads/tasks per session:
//! * `rs-host-video` (OS thread): capture → encode → `send_datagram`. Paced
//!   at the negotiated frame rate; the newest desktop image is always the one
//!   encoded at each deadline, and a changed image is never left unsent.
//! * control reader / writer tasks (reliable bidirectional stream);
//! * input task: applies remote input; dropping it releases every pressed
//!   key and button.
//! * `rs-host-audio` (OS thread, only when audio was negotiated): WASAPI
//!   loopback capture → Opus encode → `send_datagram`. Its failure never
//!   ends the session.
//! * `rs-host-gamepad` (OS thread): applies the client's gamepad
//!   snapshots to virtual pads (ViGEmBus when installed). The blocking
//!   plug-in calls stay off the async session loop; its failure never
//!   ends the session.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ruststream_capture::{CaptureError, DisplayDesc, FrameSource, TestPattern, target_size};
pub use ruststream_codec::EncoderPreference;
use ruststream_codec::{EncodeOutcome, EncoderSettings, VideoEncoder};
use ruststream_input::gamepad::{GamepadSink, NullGamepadSink, host_gamepad_sink};
use ruststream_input::{InjectBackend, Injector, NullBackend};
use ruststream_network::stream::{recv_msg, send_msg};
use ruststream_network::transport::{self, close_code};
use ruststream_network::{Connection, Endpoint, NetError, RecvStream, SendStream};
use ruststream_protocol::audio::AudioFrame;
use ruststream_protocol::cursor::CursorPosition;
use ruststream_protocol::video::FrameMeta;
use ruststream_protocol::{
    ABS_MAX, ControlMessage, DisplayInfo, Hello, InputEvent, PROTOCOL_VERSION, RejectReason,
    SessionParams, VideoCodec,
};
use ruststream_security::{
    AttemptLimiter, DeviceIdentity, Fingerprint, TrustStore, commitment, random_nonce, sas_code,
};
use ruststream_telemetry::{RateMeter, Summary, Window};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;

use crate::adapt::{BitrateController, ClientSample};
use crate::{AppContext, CoreError, Result, monotonic_micros, unix_micros};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// What the host streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceKind {
    /// The real desktop (display chosen by the client request).
    Desktop,
    /// Synthetic frames (tests, benchmarks). Never used by the desktop app.
    TestPattern { width: u32, height: u32 },
}

/// Whether remote input is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Inject,
    /// View-only (and tests).
    Ignore,
}

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub encoder_preference: EncoderPreference,
    pub device_name: String,
    pub bind: SocketAddr,
    pub allow_pairing: bool,
    pub source: SourceKind,
    pub input: InputMode,
    /// How long the host user has to answer a pairing request.
    pub pairing_timeout: Duration,
    /// Optional rendezvous relay: when set, the host also registers a
    /// session code with the relay so clients can reach it over the
    /// Internet (see [`crate::relay`]). `None` = LAN/direct only.
    pub relay: Option<SocketAddr>,
}

/// A device asks to pair. Show `code` and ask the user; answer with
/// [`PairingRequest::respond`]. Dropping it denies the request.
#[derive(Debug)]
pub struct PairingRequest {
    /// Unique per request; matches [`HostEvent::PairingCancelled::id`].
    pub id: u64,
    pub peer_name: String,
    pub fingerprint: Fingerprint,
    pub code: String,
    pub address: SocketAddr,
    responder: oneshot::Sender<bool>,
}

impl PairingRequest {
    pub fn respond(self, accept: bool) {
        let _ = self.responder.send(accept);
    }
}

/// Host-side statistics, emitted about once per second during a session.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostStats {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// Measured output rate over the last second.
    pub bitrate_mbps: f64,
    /// Encoder bitrate currently applied, after adaptation (kbps). The
    /// negotiated value in `SessionParams` is the ceiling; this is what
    /// the encoder is actually running at.
    pub bitrate_kbps: u32,
    pub encode_us: Summary,
    pub rtt_ms: f64,
}

#[derive(Debug)]
pub enum HostEvent {
    Listening(SocketAddr),
    /// The host registered with the configured relay: clients can join
    /// over the Internet with this session code (plus the usual pairing).
    RelayRegistered {
        relay: SocketAddr,
        code: ruststream_protocol::rendezvous::SessionCode,
    },
    PairingRequest(PairingRequest),
    /// The pairing request for this device expired or the client left.
    PairingCancelled {
        id: u64,
        fingerprint: Fingerprint,
    },
    Paired {
        name: String,
        fingerprint: Fingerprint,
    },
    SessionStarted {
        peer_name: String,
        fingerprint: Fingerprint,
        params: SessionParams,
        encoder: String,
    },
    Stats(HostStats),
    SessionEnded {
        peer_name: String,
        reason: String,
    },
    Warning(String),
}

/// Running host. Dropping the handle does not stop it; call [`HostHandle::shutdown`].
pub struct HostHandle {
    local_addr: SocketAddr,
    /// Session code clients use to reach this host through the relay,
    /// when one is configured.
    session_code: Option<ruststream_protocol::rendezvous::SessionCode>,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for HostHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostHandle")
            .field("local_addr", &self.local_addr)
            .finish_non_exhaustive()
    }
}

impl HostHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The relay session code of this host, if a relay is configured.
    pub fn session_code(&self) -> Option<ruststream_protocol::rendezvous::SessionCode> {
        self.session_code
    }

    /// Whether new (unknown) devices may request pairing.
    pub fn set_allow_pairing(&self, allow: bool) {
        self.shared.allow_pairing.store(allow, Ordering::Release);
    }

    /// Ends the active session, if any (the host user's "end session" button).
    pub fn end_session(&self) {
        if let Ok(active) = self.shared.active.lock()
            && let Some(conn) = active.as_ref()
        {
            conn.close(close_code::NORMAL.into(), b"ended by the host user");
        }
    }

    /// Stops accepting connections, ends the active session and waits.
    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        let _ = self.task.await;
    }
}

struct Shared {
    cfg: HostConfig,
    identity: Arc<DeviceIdentity>,
    trust: Arc<Mutex<TrustStore>>,
    events: mpsc::UnboundedSender<HostEvent>,
    limiter: Mutex<AttemptLimiter>,
    busy: AtomicBool,
    allow_pairing: AtomicBool,
    next_pairing_id: AtomicU64,
    /// Connection of the active session (for "end session").
    active: Mutex<Option<Connection>>,
}

impl Shared {
    fn emit(&self, e: HostEvent) {
        let _ = self.events.send(e);
    }

    fn record_failure(&self, ip: std::net::IpAddr) {
        if let Ok(mut l) = self.limiter.lock() {
            l.record_failure(ip, Instant::now());
        }
    }
}

/// Starts the host endpoint. Must be called from within a Tokio runtime.
pub async fn start(
    ctx: &AppContext,
    cfg: HostConfig,
    events: mpsc::UnboundedSender<HostEvent>,
) -> Result<HostHandle> {
    // With a relay, the endpoint is built on a socket we keep a clone of
    // (the relay `Bind` must leave through the QUIC socket itself).
    let (endpoint, quic_sock) = match cfg.relay {
        Some(_) => {
            let (ep, sock) = transport::server_endpoint_shared(cfg.bind, &ctx.identity)?;
            (ep, Some(sock))
        }
        None => (transport::server_endpoint(cfg.bind, &ctx.identity)?, None),
    };
    let local_addr = endpoint.local_addr()?;
    let session_code = match cfg.relay {
        Some(_) => Some(crate::relay::generate_session_code()?),
        None => None,
    };
    let relay_addr = cfg.relay;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shared = Arc::new(Shared {
        allow_pairing: AtomicBool::new(cfg.allow_pairing),
        next_pairing_id: AtomicU64::new(1),
        cfg,
        identity: ctx.identity.clone(),
        trust: ctx.trusted_clients.clone(),
        events: events.clone(),
        limiter: Mutex::new(AttemptLimiter::new(5, Duration::from_secs(60))),
        busy: AtomicBool::new(false),
        active: Mutex::new(None),
    });
    shared.emit(HostEvent::Listening(local_addr));
    tracing::info!(%local_addr, fingerprint = %ctx.identity.fingerprint(), "host listening");
    if let (Some(relay), Some(code), Some(sock)) = (relay_addr, session_code, quic_sock) {
        crate::relay::spawn_host_registration(
            crate::relay::HostRegistration {
                relay,
                code,
                endpoint: endpoint.clone(),
                quic_sock: sock,
                fingerprint: ctx.identity.fingerprint().0,
                identity: ctx.identity.clone(),
                events: events.clone(),
            },
            shutdown_rx.clone(),
        );
    }
    let task = tokio::spawn(accept_loop(shared.clone(), endpoint, shutdown_rx));
    Ok(HostHandle {
        local_addr,
        session_code,
        shutdown: shutdown_tx,
        task,
        shared,
    })
}

async fn accept_loop(shared: Arc<Shared>, endpoint: Endpoint, mut shutdown: watch::Receiver<bool>) {
    let mut sessions = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            // Reap finished connection tasks so a long-running host does not
            // accumulate completed entries.
            Some(_) = sessions.join_next(), if !sessions.is_empty() => {}
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let ip = incoming.remote_address().ip();
                let allowed = shared
                    .limiter
                    .lock()
                    .map(|mut l| l.allowed(ip, Instant::now()))
                    .unwrap_or(false);
                if !allowed {
                    tracing::warn!(%ip, "connection refused: rate limited");
                    incoming.refuse();
                    continue;
                }
                let s = shared.clone();
                let sd = shutdown.clone();
                sessions.spawn(async move {
                    let remote = incoming.remote_address();
                    if let Err(e) = serve(s, incoming, sd).await {
                        tracing::info!(%remote, error = %e, "connection ended");
                    }
                });
            }
        }
    }
    // Active sessions observe the shutdown signal and close themselves.
    let _ = timeout(Duration::from_secs(3), async {
        while sessions.join_next().await.is_some() {}
    })
    .await;
    endpoint.close(close_code::HOST_SHUTDOWN.into(), b"host stopped");
    let _ = timeout(Duration::from_secs(1), endpoint.wait_idle()).await;
}

async fn reject(conn: &Connection, send: &mut SendStream, reason: RejectReason) -> CoreError {
    let _ = send_msg(send, &ControlMessage::Rejected { reason }).await;
    let _ = send.finish();
    // Give the peer a moment to read the reason before closing.
    let _ = timeout(Duration::from_millis(300), conn.closed()).await;
    conn.close(close_code::REJECTED.into(), reason.to_string().as_bytes());
    CoreError::Rejected(reason)
}

/// Resets the "session active" state when the session ends, whatever happens.
struct BusyGuard(Arc<Shared>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        if let Ok(mut a) = self.0.active.lock() {
            *a = None;
        }
        self.0.busy.store(false, Ordering::Release);
    }
}

async fn serve(
    shared: Arc<Shared>,
    incoming: quinn::Incoming,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let remote = incoming.remote_address();
    let connecting = incoming.accept().map_err(NetError::from)?;
    let conn = timeout(HANDSHAKE_TIMEOUT, connecting)
        .await
        .map_err(|_| CoreError::Timeout("TLS handshake"))?
        .map_err(NetError::from)?;
    let fp = transport::peer_fingerprint(&conn)?;
    let (mut send, mut recv) = timeout(HANDSHAKE_TIMEOUT, conn.accept_bi())
        .await
        .map_err(|_| CoreError::Timeout("control stream"))?
        .map_err(NetError::from)?;
    let mut scratch = Vec::new();
    let hello = match timeout(HANDSHAKE_TIMEOUT, recv_msg(&mut recv, &mut scratch))
        .await
        .map_err(|_| CoreError::Timeout("hello"))??
    {
        Some(ControlMessage::Hello(h)) => h,
        _ => {
            shared.record_failure(remote.ip());
            return Err(reject(&conn, &mut send, RejectReason::InvalidRequest).await);
        }
    };
    if hello.protocol_version != PROTOCOL_VERSION {
        return Err(reject(&conn, &mut send, RejectReason::VersionMismatch).await);
    }
    if hello.validate().is_err() {
        shared.record_failure(remote.ip());
        return Err(reject(&conn, &mut send, RejectReason::InvalidRequest).await);
    }

    let trusted = shared
        .trust
        .lock()
        .map(|t| t.is_trusted(&fp))
        .unwrap_or(false);
    // A client that does not know this host yet always gets the pairing
    // ceremony, so that *it* can verify the host too.
    if !trusted || hello.request_pairing {
        if !shared.allow_pairing.load(Ordering::Acquire) {
            shared.record_failure(remote.ip());
            return Err(reject(&conn, &mut send, RejectReason::PairingDisabled).await);
        }
        // Commit–reveal: commit to our nonce before seeing the client's.
        let host_fp = shared.identity.fingerprint();
        let host_nonce = random_nonce()?;
        send_msg(
            &mut send,
            &ControlMessage::PairingRequired {
                commitment: commitment(&host_fp, &host_nonce),
            },
        )
        .await?;
        let client_nonce = match timeout(HANDSHAKE_TIMEOUT * 3, recv_msg(&mut recv, &mut scratch))
            .await
            .map_err(|_| CoreError::Timeout("pairing nonce"))??
        {
            Some(ControlMessage::PairingNonce { nonce }) => nonce,
            _ => {
                shared.record_failure(remote.ip());
                return Err(reject(&conn, &mut send, RejectReason::InvalidRequest).await);
            }
        };
        send_msg(
            &mut send,
            &ControlMessage::PairingReveal { nonce: host_nonce },
        )
        .await?;
        let (tx, rx) = oneshot::channel();
        let id = shared.next_pairing_id.fetch_add(1, Ordering::Relaxed);
        shared.emit(HostEvent::PairingRequest(PairingRequest {
            id,
            peer_name: hello.device_name.clone(),
            fingerprint: fp,
            code: sas_code(&fp, &host_fp, &client_nonce, &host_nonce),
            address: remote,
            responder: tx,
        }));
        let accepted = tokio::select! {
            r = timeout(shared.cfg.pairing_timeout, rx) => matches!(r, Ok(Ok(true))),
            _ = conn.closed() => false,
        };
        if !accepted {
            shared.emit(HostEvent::PairingCancelled {
                id,
                fingerprint: fp,
            });
            shared.record_failure(remote.ip());
            return Err(reject(&conn, &mut send, RejectReason::PairingDenied).await);
        }
        if let Ok(mut t) = shared.trust.lock() {
            t.trust(&hello.device_name, fp)?;
        }
        shared.emit(HostEvent::Paired {
            name: hello.device_name.clone(),
            fingerprint: fp,
        });
    }
    if let Ok(mut l) = shared.limiter.lock() {
        l.record_success(remote.ip());
    }
    if shared.busy.swap(true, Ordering::AcqRel) {
        return Err(reject(&conn, &mut send, RejectReason::Busy).await);
    }
    let _busy = BusyGuard(shared.clone());
    if let Ok(mut a) = shared.active.lock() {
        *a = Some(conn.clone());
    }
    if let Ok(mut t) = shared.trust.lock() {
        let _ = t.touch(&fp);
    }
    let peer_name = hello.device_name.clone();
    let reason = run_session(&shared, conn, send, recv, hello, fp, shutdown).await;
    let reason = match reason {
        Ok(r) => r,
        Err(e) => e.to_string(),
    };
    tracing::info!(peer = %peer_name, %reason, "session ended");
    shared.emit(HostEvent::SessionEnded { peer_name, reason });
    Ok(())
}

struct OpenedSource {
    source: Box<dyn FrameSource>,
    displays: Vec<DisplayInfo>,
    selected: Option<DisplayDesc>,
}

fn open_source(kind: &SourceKind, display: u32, fps: u16) -> Result<OpenedSource> {
    match kind {
        SourceKind::TestPattern { width, height } => {
            let source = TestPattern::new(*width, *height, u32::from(fps));
            let (w, h) = source.size();
            Ok(OpenedSource {
                source: Box::new(source),
                displays: vec![DisplayInfo {
                    index: 0,
                    name: "Test pattern".into(),
                    width: w,
                    height: h,
                    refresh_hz: u32::from(fps),
                    primary: true,
                }],
                selected: None,
            })
        }
        SourceKind::Desktop => {
            let descs = ruststream_capture::list_displays()?;
            let selected = descs
                .iter()
                .find(|d| d.index == display)
                .or_else(|| descs.iter().find(|d| d.primary))
                .or_else(|| descs.first())
                .cloned()
                .ok_or(CaptureError::DisplayNotFound(display))?;
            let source = ruststream_capture::open_display(selected.index)?;
            let displays = descs
                .iter()
                .map(|d| DisplayInfo {
                    index: d.index,
                    name: d.name.chars().take(64).collect(),
                    width: d.width,
                    height: d.height,
                    refresh_hz: d.refresh_hz,
                    primary: d.primary,
                })
                .take(16)
                .collect();
            Ok(OpenedSource {
                source,
                displays,
                selected: Some(selected),
            })
        }
    }
}

/// Geometry of the streamed display used by input injection, updated when
/// the host display mode changes during a session.
#[cfg(windows)]
type Geometry = Option<ruststream_input::windows::SharedDisplayRect>;
#[cfg(not(windows))]
type Geometry = Option<()>;

#[cfg(windows)]
fn rect_of(d: &DisplayDesc) -> ruststream_input::windows::DisplayRect {
    ruststream_input::windows::DisplayRect {
        left: d.left,
        top: d.top,
        width: d.width,
        height: d.height,
    }
}

fn make_injector(mode: InputMode, display: Option<&DisplayDesc>) -> (Injector, Geometry) {
    match (mode, display) {
        #[cfg(windows)]
        (InputMode::Inject, Some(d)) => {
            let geometry = Arc::new(Mutex::new(rect_of(d)));
            let backend = ruststream_input::windows::SendInputBackend::shared(geometry.clone());
            (Injector::new(Box::new(backend)), Some(geometry))
        }
        _ => {
            let _ = display;
            let backend: Box<dyn InjectBackend> = Box::new(NullBackend);
            (Injector::new(backend), None)
        }
    }
}

/// Re-reads the display layout after a mode change so absolute mouse
/// coordinates keep mapping onto the right pixels.
fn refresh_geometry(geometry: &Geometry, display_index: u32) {
    #[cfg(windows)]
    if let Some(g) = geometry.clone() {
        tokio::task::spawn_blocking(move || match ruststream_capture::list_displays() {
            Ok(list) => {
                if let Some(d) = list.iter().find(|d| d.index == display_index)
                    && let Ok(mut r) = g.lock()
                {
                    *r = rect_of(d);
                    tracing::info!(?d, "input geometry updated after mode change");
                }
            }
            Err(e) => tracing::warn!(error = %e, "cannot refresh display geometry"),
        });
    }
    #[cfg(not(windows))]
    let _ = (geometry, display_index);
}

enum VideoEvent {
    Resized(SessionParams),
    /// The remote cursor shape changed; relayed to the client on the
    /// reliable control stream.
    CursorShape(ruststream_capture::CursorShape),
    Stats {
        width: u32,
        height: u32,
        fps: f64,
        bitrate_mbps: f64,
        encode_us: Summary,
        /// Encoder bitrate applied by the video thread (after adaptation).
        bitrate_kbps: u32,
    },
    Fatal(String),
}

async fn run_session(
    shared: &Arc<Shared>,
    conn: Connection,
    mut send: SendStream,
    mut recv: RecvStream,
    hello: Hello,
    fp: Fingerprint,
    mut shutdown: watch::Receiver<bool>,
) -> Result<String> {
    let req = hello.request.clone();
    if !req.codecs.contains(&VideoCodec::H264) {
        return Err(reject(&conn, &mut send, RejectReason::NoCommonCodec).await);
    }
    let kind = shared.cfg.source.clone();
    // Audio is only meaningful for a real desktop source: a synthetic
    // pattern has no system sound, and loopback tests/benchmarks must
    // not capture the machine's real audio.
    let want_audio = req.audio && matches!(kind, SourceKind::Desktop);
    let opened = tokio::task::spawn_blocking(move || open_source(&kind, req.display, req.fps))
        .await
        .map_err(|e| CoreError::Other(e.to_string()))?;
    let opened = match opened {
        Ok(o) => o,
        Err(e) => {
            tracing::error!(error = %e, "cannot open capture");
            shared.emit(HostEvent::Warning(format!("Capture unavailable: {e}")));
            return Err(reject(&conn, &mut send, RejectReason::HostError).await);
        }
    };
    let (src_width, src_height) = opened.source.size();
    // The client may cap the streamed resolution; the host downscales
    // before encoding and announces the reduced size, never the native one.
    let (width, height) = target_size(src_width, src_height, req.max_width, req.max_height);
    if (width, height) != (src_width, src_height) {
        tracing::info!(
            src_width,
            src_height,
            width,
            height,
            "streaming at the client's requested resolution cap"
        );
    }
    let refresh = opened
        .selected
        .as_ref()
        .map(|d| d.refresh_hz)
        .filter(|&r| r > 0)
        .unwrap_or(240);
    let fps = hello
        .request
        .fps
        .min(u16::try_from(refresh).unwrap_or(u16::MAX))
        .max(1);
    let params = SessionParams {
        codec: VideoCodec::H264,
        display: opened.selected.as_ref().map_or(0, |d| d.index),
        width,
        height,
        fps,
        bitrate_kbps: hello.request.bitrate_kbps.clamp(500, 500_000),
        audio: want_audio,
    };
    let encoder = match ruststream_codec::create_encoder(EncoderSettings {
        width,
        height,
        fps: u32::from(fps),
        bitrate_kbps: params.bitrate_kbps,
        preference: shared.cfg.encoder_preference,
    }) {
        Ok(e) => e,
        Err(e) => {
            shared.emit(HostEvent::Warning(format!("Encoder unavailable: {e}")));
            return Err(reject(&conn, &mut send, RejectReason::HostError).await);
        }
    };
    let encoder_name = encoder.info().name.to_string();
    send_msg(
        &mut send,
        &ControlMessage::Welcome {
            host_name: shared.cfg.device_name.chars().take(64).collect(),
            session: params,
            displays: opened.displays.clone(),
        },
    )
    .await?;
    shared.emit(HostEvent::SessionStarted {
        peer_name: hello.device_name.clone(),
        fingerprint: fp,
        params,
        encoder: encoder_name.clone(),
    });
    tracing::info!(peer = %hello.device_name, ?params, encoder = %encoder_name, "session started");

    // Control writer.
    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let writer = tokio::spawn(async move {
        while let Some(m) = ctl_rx.recv().await {
            if send_msg(&mut send, &m).await.is_err() {
                break;
            }
        }
        let _ = send.finish();
    });
    // Control reader (cancel-safe consumption through a channel).
    let (in_tx, mut in_rx) = mpsc::channel::<ControlMessage>(32);
    let reader = tokio::spawn(async move {
        let mut scratch = Vec::new();
        while let Ok(Some(m)) = recv_msg::<ControlMessage>(&mut recv, &mut scratch).await {
            if m.validate().is_err() || in_tx.send(m).await.is_err() {
                break;
            }
        }
    });
    // Input.
    let (injector, geometry) = make_injector(shared.cfg.input, opened.selected.as_ref());
    let input = tokio::spawn(input_loop(conn.clone(), injector));
    // Gamepads: snapshots arrive on the control stream but are applied
    // by a dedicated thread — plugging a virtual pad in can block
    // briefly (ViGEm `wait_ready`), which must not stall this loop. In
    // view-only mode the sink discards everything.
    let (pad_tx, pad_rx) = std::sync::mpsc::channel::<PadMsg>();
    let pad_input_mode = shared.cfg.input;
    let gamepad = std::thread::Builder::new()
        .name("rs-host-gamepad".into())
        .spawn(move || gamepad_loop(pad_input_mode, pad_rx))
        .map_err(|e| CoreError::Other(format!("cannot spawn gamepad thread: {e}")))?;
    // Video.
    let stop = Arc::new(AtomicBool::new(false));
    let keyframe = Arc::new(AtomicBool::new(false));
    // Adaptive bitrate: the negotiated bitrate is a ceiling. The session
    // loop steers the target from the client's reports (see
    // `crate::adapt`); the video thread applies it to the encoder.
    let mut bitrate_ctl = BitrateController::new(params.bitrate_kbps, u32::from(fps));
    let bitrate_target = Arc::new(AtomicU32::new(params.bitrate_kbps));
    let (video_tx, mut video_rx) = mpsc::unbounded_channel();
    let video = {
        let ctx = VideoCtx {
            conn: conn.clone(),
            source: opened.source,
            encoder,
            params,
            max_width: req.max_width,
            max_height: req.max_height,
            bitrate: bitrate_target.clone(),
            stop: stop.clone(),
            keyframe: keyframe.clone(),
            events: video_tx,
        };
        std::thread::Builder::new()
            .name("rs-host-video".into())
            .spawn(move || video_loop(ctx))?
    };
    // Audio (negotiated only): a failure to spawn is logged by the
    // thread itself or tolerated here — never a session failure.
    let audio = if params.audio {
        let conn = conn.clone();
        let stop = stop.clone();
        match std::thread::Builder::new()
            .name("rs-host-audio".into())
            .spawn(move || audio_loop(conn, stop))
        {
            Ok(h) => Some(h),
            Err(e) => {
                tracing::warn!(error = %e, "cannot spawn audio thread; session continues without audio");
                None
            }
        }
    } else {
        None
    };

    let reason = loop {
        tokio::select! {
            m = in_rx.recv() => match m {
                Some(ControlMessage::RequestKeyframe) => keyframe.store(true, Ordering::Release),
                Some(ControlMessage::Ping { nonce }) => {
                    let _ = ctl_tx.send(ControlMessage::Pong { nonce });
                }
                Some(ControlMessage::TimeSyncRequest { client_send_us }) => {
                    // Both stamps are taken around the send so the
                    // client can subtract our processing time; the
                    // channel hop to the writer task is not measured
                    // (sub-millisecond on a local task queue).
                    let host_recv_us = monotonic_micros();
                    let _ = ctl_tx.send(ControlMessage::TimeSyncResponse {
                        client_send_us,
                        host_recv_us,
                        host_send_us: monotonic_micros(),
                    });
                }
                Some(ControlMessage::ClientReport { frames_decoded, frames_dropped, decode_us_p50, display_latency_us_p50 }) => {
                    if let Some(us) = display_latency_us_p50 {
                        tracing::debug!(
                            estimated_display_latency_ms = f64::from(us) / 1000.0,
                            "client reports its estimated display latency"
                        );
                    }
                    let sample = ClientSample {
                        frames_decoded,
                        frames_dropped,
                        decode_us_p50,
                        rtt_ms: conn.rtt().as_secs_f64() * 1000.0,
                    };
                    if let Some(event) = bitrate_ctl.observe(sample, Instant::now()) {
                        tracing::info!(
                            target_kbps = event.target_kbps,
                            reason = ?event.reason,
                            ceiling_kbps = bitrate_ctl.ceiling_kbps(),
                            "adaptive bitrate: new encoder target"
                        );
                        bitrate_target.store(event.target_kbps, Ordering::Release);
                    }
                }
                Some(ControlMessage::GamepadState(state)) => {
                    let _ = pad_tx.send(PadMsg::State(state));
                }
                Some(ControlMessage::GamepadRemoved { slot }) => {
                    let _ = pad_tx.send(PadMsg::Removed(slot));
                }
                Some(ControlMessage::Goodbye { .. }) => break "client disconnected".to_string(),
                Some(other) => tracing::debug!(?other, "ignored control message"),
                None => break "control stream closed".to_string(),
            },
            v = video_rx.recv() => match v {
                Some(VideoEvent::Resized(p)) => {
                    refresh_geometry(&geometry, p.display);
                    let _ = ctl_tx.send(ControlMessage::SessionChanged(p));
                }
                Some(VideoEvent::CursorShape(shape)) => {
                    let msg = ControlMessage::CursorShape {
                        width: shape.width,
                        height: shape.height,
                        hotspot_x: shape.hotspot_x,
                        hotspot_y: shape.hotspot_y,
                        rgba: shape.rgba,
                    };
                    // A shape that cannot pass wire validation (e.g. too
                    // large for one framed message) is dropped here instead
                    // of killing the control writer with a framing error.
                    if msg.validate().is_ok() {
                        let _ = ctl_tx.send(msg);
                    } else {
                        tracing::debug!("cursor shape dropped: fails wire validation");
                    }
                }
                Some(VideoEvent::Stats { width, height, fps, bitrate_mbps, encode_us, bitrate_kbps }) => {
                    shared.emit(HostEvent::Stats(HostStats {
                        width,
                        height,
                        fps,
                        bitrate_mbps,
                        bitrate_kbps,
                        encode_us,
                        rtt_ms: conn.rtt().as_secs_f64() * 1000.0,
                    }));
                }
                Some(VideoEvent::Fatal(e)) => break format!("video pipeline error: {e}"),
                None => break "video pipeline stopped".to_string(),
            },
            e = conn.closed() => break describe_close(&e),
            _ = shutdown.changed() => {
                let _ = ctl_tx.send(ControlMessage::Goodbye { reason: "host stopped".into() });
                break "host stopped".to_string();
            }
        }
    };

    stop.store(true, Ordering::Release);
    drop(ctl_tx);
    // Closing the gamepad channel ends its thread, which neutralises and
    // unplugs every virtual pad (see `gamepad_loop`).
    drop(pad_tx);
    let _ = timeout(Duration::from_millis(200), writer).await;
    conn.close(close_code::NORMAL.into(), b"session ended");
    reader.abort();
    // Aborting the input task drops the injector, which releases every key.
    input.abort();
    let _ = input.await;
    let _ = tokio::task::spawn_blocking(move || gamepad.join()).await;
    let _ = tokio::task::spawn_blocking(move || video.join()).await;
    if let Some(audio) = audio {
        let _ = tokio::task::spawn_blocking(move || audio.join()).await;
    }
    Ok(reason)
}

pub(crate) fn describe_close(e: &quinn::ConnectionError) -> String {
    match e {
        quinn::ConnectionError::ApplicationClosed(c) => {
            let reason = String::from_utf8_lossy(&c.reason);
            if reason.is_empty() {
                "closed by peer".to_string()
            } else {
                format!("closed by peer: {reason}")
            }
        }
        quinn::ConnectionError::TimedOut => "connection timed out".to_string(),
        quinn::ConnectionError::LocallyClosed => "closed".to_string(),
        other => other.to_string(),
    }
}

/// Streams the host's system audio for one session: WASAPI loopback
/// capture → Opus → datagrams (see `ruststream_audio`). Runs on the
/// `rs-host-audio` thread and shares the session's `stop` flag.
///
/// Every failure mode — no output device, device unplugged mid-session,
/// unsupported platform — only ends this thread, with a warning: the
/// video session must never die because of audio.
fn audio_loop(conn: Connection, stop: Arc<AtomicBool>) {
    let mut encoder = match ruststream_audio::codec::OpusEncoder::new() {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(error = %e, "audio encoder unavailable; session continues without audio");
            return;
        }
    };
    let mut seq: u32 = 0;
    let result = ruststream_audio::run_capture(&stop, |frame| match encoder.encode(frame) {
        Ok(packet) => {
            let datagram = AudioFrame {
                seq,
                timestamp_us: unix_micros(),
                payload: packet,
            };
            seq = seq.wrapping_add(1);
            if let Err(e) = ruststream_network::audio::send_audio(&conn, datagram)
                && !matches!(
                    e,
                    NetError::Datagram(quinn::SendDatagramError::ConnectionLost(_))
                )
            {
                tracing::debug!(error = %e, "audio datagram failed");
            }
        }
        Err(e) => tracing::debug!(error = %e, "audio encode failed"),
    });
    match result {
        Ok(()) => tracing::info!("audio capture stopped"),
        Err(e) => {
            tracing::warn!(error = %e, "audio capture ended; session continues without audio");
        }
    }
}

/// One gamepad instruction for the `rs-host-gamepad` thread.
enum PadMsg {
    State(ruststream_protocol::GamepadState),
    Removed(u8),
}

/// Applies gamepad snapshots on the `rs-host-gamepad` thread. The sink
/// is created here (connecting to ViGEmBus may block briefly) and
/// released when the channel closes — i.e. at the end of the session —
/// which neutralises and unplugs every virtual pad. In view-only mode
/// the sink is a no-op. A sink problem can never escape this thread.
fn gamepad_loop(mode: InputMode, rx: std::sync::mpsc::Receiver<PadMsg>) {
    let mut sink: Box<dyn GamepadSink> = match mode {
        InputMode::Inject => host_gamepad_sink(),
        InputMode::Ignore => Box::new(NullGamepadSink),
    };
    while let Ok(msg) = rx.recv() {
        match msg {
            PadMsg::State(state) => sink.apply(&state),
            PadMsg::Removed(slot) => sink.remove(slot),
        }
    }
    sink.release_all();
}

async fn input_loop(conn: Connection, mut injector: Injector) {
    let Ok(mut recv) = conn.accept_uni().await else {
        return;
    };
    let mut scratch = Vec::new();
    while let Ok(Some(ev)) = recv_msg::<InputEvent>(&mut recv, &mut scratch).await {
        if let Err(e) = injector.apply(ev) {
            tracing::debug!(error = %e, "input not applied");
        }
    }
    // `injector` is dropped here → release_all.
}

struct VideoCtx {
    conn: Connection,
    source: Box<dyn FrameSource>,
    encoder: Box<dyn VideoEncoder>,
    params: SessionParams,
    /// The client's resolution cap from the session request (0 = no limit
    /// on that axis), reapplied whenever the source size changes.
    max_width: u32,
    max_height: u32,
    /// Adaptive-bitrate target (kbps) steered by the session loop; the
    /// video thread applies it to the encoder when it changes.
    bitrate: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    events: mpsc::UnboundedSender<VideoEvent>,
}

/// Normalises a display-pixel coordinate to `0..=ABS_MAX`, mirroring
/// [`InputEvent::abs_from_view`] (the mapping clients use for absolute
/// input, applied here in the opposite direction). Out-of-display
/// positions (pointer on another screen) are clamped to the edges.
fn normalize_cursor_coord(v: i32, extent: u32) -> u16 {
    if extent <= 1 {
        return 0;
    }
    let t = v.clamp(0, extent as i32 - 1) as f32 / (extent - 1) as f32;
    (t.clamp(0.0, 1.0) * f32::from(ABS_MAX)).round() as u16
}

fn video_loop(mut c: VideoCtx) {
    #[cfg(windows)]
    let _timer = ruststream_platform_windows::HighResolutionTimer::new();
    let interval = Duration::from_secs_f64(1.0 / f64::from(c.params.fps.max(1)));
    let mut next_due = Instant::now();
    let mut pending = false;
    let mut force_key = true;
    let mut frame_id: u32 = 0;
    let mut cursor_seq: u32 = 0;
    let mut last_cursor: Option<(u16, u16, bool)> = None;
    let mut bits = Vec::with_capacity(1 << 20);
    let mut encode_w = Window::new(600);
    let mut rate = RateMeter::new(Duration::from_secs(1));
    let mut last_stats = Instant::now();
    // Streamed (post-scale) size, announced in `params`; the source size is
    // tracked separately so a mid-session source change re-derives the
    // streamed size from the client's cap.
    let mut size = (c.params.width, c.params.height);
    let mut src_size = c.source.size();
    let mut scaled: Vec<u8> = Vec::new();
    let mut capture_errors = 0u32;
    // Bitrate currently applied to the encoder, and whether the encoder
    // already refused a live retune (then the session stays at the
    // negotiated bitrate and this is not retried every frame).
    let mut applied_kbps = c.params.bitrate_kbps;
    let mut bitrate_unsupported = false;

    while !c.stop.load(Ordering::Acquire) {
        if c.keyframe.swap(false, Ordering::AcqRel) {
            force_key = true;
            pending = true;
        }
        let now = Instant::now();
        let wait = if pending {
            next_due.saturating_duration_since(now)
        } else {
            Duration::from_millis(50)
        };
        match c.source.next_frame(wait) {
            Ok(Some(_)) => {
                pending = true;
                capture_errors = 0;
            }
            Ok(None) => {}
            Err(CaptureError::AccessLost) => {
                // Secure desktop or mode change: retry quietly.
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(e) => {
                capture_errors += 1;
                if capture_errors > 50 {
                    let _ = c.events.send(VideoEvent::Fatal(e.to_string()));
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
        }
        // Remote cursor: polled after every capture pass, because a
        // pointer-only update produces no frame and must still reach the
        // client. Nothing is allocated or sent unless something changed:
        // a new shape is relayed once (reliable control stream), a moved
        // or shown/hidden pointer goes out as one small datagram.
        if let Some(cur) = c.source.cursor_state() {
            if let Some(shape) = cur.shape {
                let _ = c.events.send(VideoEvent::CursorShape(shape));
            }
            let pos = (
                normalize_cursor_coord(cur.x, src_size.0),
                normalize_cursor_coord(cur.y, src_size.1),
                cur.visible,
            );
            if last_cursor != Some(pos) {
                last_cursor = Some(pos);
                cursor_seq = cursor_seq.wrapping_add(1);
                let update = CursorPosition {
                    seq: cursor_seq,
                    x: pos.0,
                    y: pos.1,
                    visible: pos.2,
                };
                match ruststream_network::cursor::send_cursor(&c.conn, update) {
                    Ok(()) => {}
                    Err(NetError::Datagram(quinn::SendDatagramError::ConnectionLost(_))) => {
                        break;
                    }
                    Err(e) => tracing::debug!(error = %e, "cursor datagram failed"),
                }
            }
        }
        let now = Instant::now();
        if !pending || now < next_due {
            continue;
        }
        let Some(frame) = c.source.last_frame() else {
            continue;
        };
        if (frame.width, frame.height) != src_size {
            src_size = (frame.width, frame.height);
            let streamed = target_size(frame.width, frame.height, c.max_width, c.max_height);
            if streamed != size {
                size = streamed;
                c.params.width = size.0;
                c.params.height = size.1;
                let _ = c.events.send(VideoEvent::Resized(c.params));
                force_key = true;
            }
        }
        let timestamp_us =
            unix_micros().saturating_sub(frame.captured_at.elapsed().as_micros() as u64);
        // Same capture instant on the host monotonic clock: this is the
        // stamp the client's clock-sync offset makes interpretable.
        let captured_at_us =
            monotonic_micros().saturating_sub(frame.captured_at.elapsed().as_micros() as u64);
        let t0 = Instant::now();
        // Downscale to the streamed size when the cap reduced it; the
        // encoder only ever sees frames at `size`.
        let (encode_data, enc_w, enc_h): (&[u8], u32, u32) = if (frame.width, frame.height) != size
        {
            ruststream_capture::scale_bgra(
                frame.data,
                frame.width,
                frame.height,
                &mut scaled,
                size.0,
                size.1,
            );
            (&scaled, size.0, size.1)
        } else {
            (frame.data, frame.width, frame.height)
        };
        // Adaptive bitrate: apply a new target before encoding this
        // frame. If the backend answers an error (unsupported retune),
        // it is logged once and the session keeps the negotiated
        // bitrate — never a fatal error, never a silent pretend-success.
        // No host-side keyframe is forced here: a backend that had to
        // recreate itself to apply the change forces one internally
        // (OpenH264), a live CODECAPI retune needs none (Media
        // Foundation).
        if !bitrate_unsupported {
            let wanted = c.bitrate.load(Ordering::Acquire);
            if wanted != applied_kbps {
                match c.encoder.set_bitrate(wanted) {
                    Ok(()) => {
                        tracing::info!(bitrate_kbps = wanted, "encoder bitrate applied");
                        applied_kbps = wanted;
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            negotiated_kbps = applied_kbps,
                            "encoder cannot change bitrate live; keeping the negotiated bitrate"
                        );
                        bitrate_unsupported = true;
                    }
                }
            }
        }
        let outcome = c
            .encoder
            .encode(encode_data, enc_w, enc_h, force_key, &mut bits);
        match outcome {
            Ok(EncodeOutcome::Encoded { keyframe }) => {
                encode_w.record_duration(t0.elapsed());
                if keyframe {
                    force_key = false;
                }
                let meta = FrameMeta {
                    frame_id,
                    keyframe,
                    timestamp_us,
                    captured_at_us,
                };
                frame_id = frame_id.wrapping_add(1);
                match ruststream_network::video::send_frame(&c.conn, meta, &bits) {
                    Ok(_) => rate.record(now, bits.len() as u64),
                    Err(NetError::Datagram(quinn::SendDatagramError::ConnectionLost(_))) => break,
                    Err(e) => {
                        let _ = c.events.send(VideoEvent::Fatal(e.to_string()));
                        break;
                    }
                }
            }
            Ok(EncodeOutcome::Skipped) => {}
            Err(e) => {
                let _ = c.events.send(VideoEvent::Fatal(e.to_string()));
                break;
            }
        }
        pending = false;
        next_due = if now > next_due + interval {
            now + interval
        } else {
            next_due + interval
        };
        if last_stats.elapsed() >= Duration::from_secs(1) {
            last_stats = Instant::now();
            let _ = c.events.send(VideoEvent::Stats {
                width: size.0,
                height: size.1,
                fps: rate.rate(last_stats),
                bitrate_mbps: rate.bitrate(last_stats) / 1e6,
                encode_us: encode_w.summary(),
                bitrate_kbps: applied_kbps,
            });
        }
    }
}

//! RustStream desktop application: one window, both roles (host and client).
//!
//! Threading: Slint runs on the main thread; the engine runs on a Tokio
//! runtime. Background tasks talk to the UI exclusively through
//! [`post`] (`slint::invoke_from_event_loop`), and all UI state lives in a
//! thread-local [`App`] owned by the main thread.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ruststream_core::client::{self, ClientConfig, ClientEvent, ClientHandle};
use ruststream_core::host::{
    self, HostConfig, HostEvent, HostHandle, HostStats, InputMode, PairingRequest, SourceKind,
};
use ruststream_core::network::discovery::{
    self, Beacon, DiscoveredHost, tokio_util_lite::CancelFlag,
};
use ruststream_core::protocol::{ABS_MAX, DisplayInfo, InputEvent, MouseButton, RejectReason};
use ruststream_core::relmouse::RelativeMouse;
use ruststream_core::security::{Fingerprint, ServerPolicy};
use ruststream_core::settings::{
    Advanced, Profile, SavedComputer, Settings, Theme as ThemePref, parse_address, resolve,
};
use ruststream_core::telemetry::SessionStats;
use ruststream_core::{AppContext, Paths};
use slint::{
    ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel,
};
use tokio::sync::mpsc;

mod ui {
    // Generated code: Slint components do not implement Debug.
    #![allow(missing_debug_implementations, clippy::all, clippy::unwrap_used)]
    slint::include_modules!();
}
mod update;
use ui::*;

/// How long a LAN beacon keeps a computer marked as "on the network".
const DISCOVERY_TTL: Duration = Duration::from_secs(6);

enum UiMsg {
    HostStarted(Result<HostHandle, String>),
    Host(HostEvent),
    Discovered(DiscoveredHost),
    Resolved {
        session: u64,
        result: Result<SocketAddr, String>,
    },
    Client {
        session: u64,
        event: ClientEvent,
    },
    KeyboardEscape,
    UpdateChecked(Result<Option<update::UpdateInfo>, String>),
    UpdateInstalled(Result<String, String>),
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => guard.as_mut().map(f),
        Err(_) => {
            tracing::error!("re-entrant UI state access");
            None
        }
    })
}

/// Delivers a message to the UI thread.
fn post(msg: UiMsg) {
    let _ = slint::invoke_from_event_loop(move || {
        with_app(|app| app.on_msg(msg));
    });
}

/// Latest decoded picture, handed from the decoder thread to the UI thread.
/// Only one UI update is ever queued: the UI always shows the newest frame.
struct FrameSlot {
    frame: Mutex<Option<SharedPixelBuffer<Rgba8Pixel>>>,
    pending: AtomicBool,
}

struct Target {
    name: String,
    address: String,
    pinned: Option<Fingerprint>,
    display: u32,
    /// Set for an Internet connection through the relay: `address` is
    /// then the relay's address and the session is joined by this code.
    relay_code: Option<ruststream_core::protocol::rendezvous::SessionCode>,
}

struct ClientSession {
    id: u64,
    handle: Option<ClientHandle>,
    target: Target,
    connected: bool,
    displays: Vec<DisplayInfo>,
    /// Set when the user switches the remote display: reconnect afterwards.
    reconnect_display: Option<u32>,
    foreground: bool,
    /// Relative-mouse (pointer lock) state machine; see
    /// [`App::lock_pointer`].
    relmouse: RelativeMouse,
    #[cfg(windows)]
    keyboard: Option<ruststream_input::windows::KeyboardCapture>,
}

struct App {
    ui: AppWindow,
    rt: tokio::runtime::Runtime,
    ctx: AppContext,
    settings: Settings,
    host: Option<HostHandle>,
    host_starting: bool,
    announce_stop: Option<CancelFlag>,
    pairing: Option<PairingRequest>,
    host_peer: Option<String>,
    /// Session code of this computer on the relay ("" when not registered).
    relay_code: String,
    host_encoder: String,
    client_decoder: String,
    discovered: HashMap<Fingerprint, (DiscoveredHost, Instant)>,
    discovery_stop: CancelFlag,
    client: Option<ClientSession>,
    next_session: u64,
    frames: Arc<FrameSlot>,
    link: LinkHistory,
    /// Newest applicable published release, once a check found one.
    update: Option<update::UpdateInfo>,
    update_checking: bool,
    /// Whether the running check was asked from Settings (its result
    /// is reported even when nothing is available).
    update_manual: bool,
}

/// Recent bitrate / round-trip samples of the active session, for the home
/// page sparklines. Cleared when a session starts or ends.
#[derive(Debug, Default)]
struct LinkHistory {
    bitrate: VecDeque<f64>,
    rtt: VecDeque<f64>,
}

const LINK_HISTORY_LEN: usize = 40;

impl LinkHistory {
    fn push(&mut self, bitrate_mbps: f64, rtt_ms: f64) {
        for (q, v) in [(&mut self.bitrate, bitrate_mbps), (&mut self.rtt, rtt_ms)] {
            if q.len() == LINK_HISTORY_LEN {
                q.pop_front();
            }
            q.push_back(if v.is_finite() { v.max(0.0) } else { 0.0 });
        }
    }

    fn clear(&mut self) {
        self.bitrate.clear();
        self.rtt.clear();
    }
}

/// SVG path of a smooth sparkline on a 100×28 viewbox (empty with fewer
/// than two samples). The scale starts at zero so small jitter stays small;
/// segments are Catmull-Rom splines converted to cubic Béziers.
fn sparkline_path(samples: &VecDeque<f64>) -> String {
    use std::fmt::Write as _;
    if samples.len() < 2 {
        return String::new();
    }
    let max = samples.iter().copied().fold(0.0_f64, f64::max).max(1e-9);
    let step = 100.0 / (samples.len() - 1) as f64;
    let pts: Vec<(f64, f64)> = samples
        .iter()
        .enumerate()
        .map(|(i, v)| (i as f64 * step, 26.0 - v / max * 23.0))
        .collect();
    let at = |i: usize| pts[i.min(pts.len() - 1)];
    let mut path = format!("M{:.1} {:.1}", pts[0].0, pts[0].1);
    for i in 0..pts.len() - 1 {
        let (p0, p1, p2, p3) = (at(i.saturating_sub(1)), at(i), at(i + 1), at(i + 2));
        let c1 = (p1.0 + (p2.0 - p0.0) / 6.0, p1.1 + (p2.1 - p0.1) / 6.0);
        let c2 = (p2.0 - (p3.0 - p1.0) / 6.0, p2.1 - (p3.1 - p1.1) / 6.0);
        let _ = write!(
            path,
            " C{:.1} {:.1} {:.1} {:.1} {:.1} {:.1}",
            c1.0, c1.1, c2.0, c2.1, p2.0, p2.1
        );
    }
    path
}

/// Dark title bar matching the app background (cosmetic, Windows only).
fn style_title_bar(ui: &AppWindow, dark: bool) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let handle = ui.window().window_handle();
        let raw = handle.window_handle().map(|h| h.as_raw());
        tracing::debug!(?raw, "title bar handle");
        if let Ok(RawWindowHandle::Win32(w)) = raw {
            // Theme.bg #060914 as 0x00BBGGRR.
            ruststream_platform_windows::style_title_bar(
                w.hwnd.get(),
                dark,
                dark.then_some(0x0014_0906),
            );
        }
    }
    #[cfg(not(windows))]
    let _ = (ui, dark);
}

fn s(v: impl AsRef<str>) -> SharedString {
    SharedString::from(v.as_ref())
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn local_ip() -> Option<std::net::IpAddr> {
    // Connecting a UDP socket only selects a route: no packet is sent.
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.0.2.1:9").ok()?;
    Some(sock.local_addr().ok()?.ip())
}

fn relative_time(unix: Option<u64>) -> String {
    let Some(t) = unix else {
        return "jamais connecté".into();
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let d = now.saturating_sub(t);
    match d {
        0..60 => "vu à l'instant".into(),
        60..3600 => format!("vu il y a {} min", d / 60),
        3600..86_400 => format!("vu il y a {} h", d / 3600),
        _ => format!("vu il y a {} j", d / 86_400),
    }
}

fn reject_text(r: RejectReason) -> &'static str {
    match r {
        RejectReason::VersionMismatch => {
            "Les deux ordinateurs n'ont pas des versions compatibles de RustStream."
        }
        RejectReason::PairingDenied => "La connexion a été refusée sur l'autre ordinateur.",
        RejectReason::PairingDisabled => {
            "L'autre ordinateur n'accepte pas de nouveaux appareils (Paramètres › Accepter de nouveaux appareils)."
        }
        RejectReason::Busy => "L'autre ordinateur est déjà en session avec un autre appareil.",
        RejectReason::RateLimited => "Trop de tentatives. Réessayez dans une minute.",
        RejectReason::NoCommonCodec => "Aucun format vidéo commun entre les deux ordinateurs.",
        RejectReason::InvalidRequest => "L'autre ordinateur a jugé la demande invalide.",
        RejectReason::HostError => {
            "L'ordinateur distant n'a pas pu démarrer la capture de l'écran ou l'encodage."
        }
    }
}

fn error_text(reason: &str) -> String {
    let r = reason.to_lowercase();
    if r.contains("certificate") {
        "L'identité de l'ordinateur distant ne correspond pas à celle enregistrée. Connexion bloquée par sécurité. S'il a été réinstallé, retirez-le de la liste puis ajoutez-le à nouveau.".into()
    } else if r.contains("timed out") || r.contains("timeout") {
        "Ordinateur injoignable. Vérifiez qu'il est allumé, que « Partager » y est activé et que le pare-feu Windows autorise RustStream.".into()
    } else if r.contains("resolve") {
        "Adresse introuvable. Vérifiez le nom ou l'adresse IP.".into()
    } else if r.contains("skipped the pairing") {
        "L'ordinateur distant n'a pas présenté de code de vérification : connexion bloquée par sécurité.".into()
    } else {
        format!("La connexion s'est interrompue ({reason}).")
    }
}

fn session_stat_lines(st: &SessionStats, decoder: &str) -> Vec<StatLine> {
    let ms = |us: u64| us as f64 / 1000.0;
    vec![
        StatLine {
            label: s("Résolution"),
            value: s(format!("{} × {}", st.width, st.height)),
        },
        StatLine {
            label: s("Images par seconde"),
            value: s(format!("{:.0}", st.fps)),
        },
        StatLine {
            label: s("Débit"),
            value: s(format!("{:.1} Mbit/s", st.bitrate_mbps)),
        },
        StatLine {
            label: s("Latence réseau (aller-retour)"),
            value: s(format!("{:.1} ms", st.rtt_ms)),
        },
        StatLine {
            label: s("Décodage p50 / p95"),
            value: s(format!(
                "{:.1} / {:.1} ms",
                ms(st.decode_us.p50),
                ms(st.decode_us.p95)
            )),
        },
        StatLine {
            label: s("Latence d'affichage estimée p50 / p95"),
            value: if st.estimated_display_latency_us.count > 0 {
                s(format!(
                    "{:.1} / {:.1} ms",
                    ms(st.estimated_display_latency_us.p50),
                    ms(st.estimated_display_latency_us.p95)
                ))
            } else {
                s("—")
            },
        },
        StatLine {
            label: s("Images abandonnées"),
            value: s(st.frames_dropped.to_string()),
        },
        StatLine {
            label: s("Paquets perdus"),
            value: s(st.lost_packets.to_string()),
        },
        StatLine {
            label: s("Décodeur"),
            value: s(decoder),
        },
    ]
}

fn host_stat_lines(st: &HostStats, encoder: &str) -> Vec<StatLine> {
    let ms = |us: u64| us as f64 / 1000.0;
    vec![
        StatLine {
            label: s("Résolution"),
            value: s(format!("{} × {}", st.width, st.height)),
        },
        StatLine {
            label: s("Images par seconde"),
            value: s(format!("{:.0}", st.fps)),
        },
        StatLine {
            label: s("Débit"),
            value: s(format!("{:.1} Mbit/s", st.bitrate_mbps)),
        },
        StatLine {
            label: s("Encodage p50 / p95"),
            value: s(format!(
                "{:.1} / {:.1} ms",
                ms(st.encode_us.p50),
                ms(st.encode_us.p95)
            )),
        },
        StatLine {
            label: s("Latence réseau (aller-retour)"),
            value: s(format!("{:.1} ms", st.rtt_ms)),
        },
        StatLine {
            label: s("Encodeur"),
            value: s(encoder),
        },
    ]
}

fn profile_index(p: Profile) -> i32 {
    match p {
        Profile::Auto => 0,
        Profile::Performance => 1,
        Profile::Quality => 2,
    }
}

impl App {
    fn save_settings(&self) {
        if let Err(e) = self.settings.save(&self.ctx.paths.settings()) {
            self.show_error(format!("Impossible d'enregistrer les paramètres : {e}"));
        }
    }

    fn push_link(&mut self, bitrate_mbps: f64, rtt_ms: f64) {
        self.link.push(bitrate_mbps, rtt_ms);
        self.ui
            .set_net_value(s(format!("{bitrate_mbps:.1} Mbit/s")));
        self.ui.set_latency_value(s(format!("{rtt_ms:.1} ms")));
        self.ui.set_net_spark(s(sparkline_path(&self.link.bitrate)));
        self.ui.set_latency_spark(s(sparkline_path(&self.link.rtt)));
    }

    fn clear_link(&mut self) {
        self.link.clear();
        self.ui.set_net_value(s("—"));
        self.ui.set_latency_value(s("—"));
        self.ui.set_net_spark(s(""));
        self.ui.set_latency_spark(s(""));
    }

    fn show_error(&self, msg: impl AsRef<str>) {
        self.ui.set_error_text(s(msg));
    }

    // ---------- UI refresh ----------

    fn refresh_all(&self) {
        let ui = &self.ui;
        ui.set_device_name(s(&self.settings.device_name));
        let fp = self.ctx.identity.fingerprint();
        ui.set_fingerprint(s(fp.short()));
        ui.set_fingerprint_full(s(fp.to_hex()));
        ui.set_port(i32::from(self.settings.host_port));
        ui.set_dark(self.settings.theme == ThemePref::Dark);
        ui.set_animations(self.settings.animations);
        ui.set_profile(profile_index(self.settings.profile));
        ui.set_advanced(self.settings.advanced.is_some());
        if let Some(a) = self.settings.advanced {
            ui.set_adv_fps(i32::from(a.fps));
            ui.set_adv_bitrate(i32::try_from(a.bitrate_kbps / 1000).unwrap_or(20));
        }
        ui.set_allow_pairing(self.settings.allow_pairing);
        ui.set_audio_enabled(self.settings.audio_enabled);
        ui.set_relay_enabled(self.settings.relay_enabled);
        ui.set_relay_address(s(&self.settings.relay_address));
        ui.invoke_apply_theme();
        self.refresh_hosting();
        self.refresh_computers();
        self.refresh_trusted();
    }

    fn refresh_hosting(&self) {
        let ui = &self.ui;
        ui.set_hosting(self.settings.hosting_enabled);
        let addr = local_ip().map_or_else(
            || format!("port {}", self.settings.host_port),
            |ip| format!("{ip}:{}", self.settings.host_port),
        );
        ui.set_local_address(s(addr));
        ui.set_relay_code(s(&self.relay_code));
        ui.set_host_session_peer(s(self.host_peer.clone().unwrap_or_default()));
    }

    fn refresh_computers(&self) {
        let own = self.ctx.identity.fingerprint();
        let now = Instant::now();
        let live = |fp: &Fingerprint| {
            self.discovered
                .get(fp)
                .filter(|(_, seen)| now.duration_since(*seen) < DISCOVERY_TTL)
                .map(|(h, _)| h)
        };
        let mut items = Vec::new();
        for c in &self.settings.computers {
            let online = live(&c.fingerprint);
            items.push(ComputerItem {
                id: s(format!("saved:{}", c.fingerprint.to_hex())),
                name: s(&c.name),
                address: s(online.map_or_else(|| c.address.clone(), |h| h.addr.to_string())),
                status: s(if online.is_some() {
                    "Sur le réseau"
                } else {
                    "Enregistré"
                }),
                online: online.is_some(),
                saved: true,
                fingerprint: s(c.fingerprint.short()),
            });
        }
        let mut lan: Vec<_> = self
            .discovered
            .values()
            .filter(|(h, seen)| {
                now.duration_since(*seen) < DISCOVERY_TTL
                    && h.fingerprint != own
                    && !self
                        .settings
                        .computers
                        .iter()
                        .any(|c| c.fingerprint == h.fingerprint)
            })
            .map(|(h, _)| h)
            .collect();
        lan.sort_by(|a, b| a.name.cmp(&b.name));
        for h in lan {
            items.push(ComputerItem {
                id: s(format!("lan:{}", h.fingerprint.to_hex())),
                name: s(&h.name),
                address: s(h.addr.to_string()),
                status: s("Nouveau · réseau local"),
                online: true,
                saved: false,
                fingerprint: s(h.fingerprint.short()),
            });
        }
        self.ui.set_computers(model(items));
    }

    fn refresh_trusted(&self) {
        let items = self
            .ctx
            .trusted_clients
            .lock()
            .map(|t| {
                t.devices()
                    .iter()
                    .map(|d| TrustedItem {
                        id: s(d.fingerprint.to_hex()),
                        name: s(&d.name),
                        fingerprint: s(d.fingerprint.short()),
                        last_seen: s(relative_time(d.last_seen)),
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.ui.set_trusted(model(items));
    }

    // ---------- Hosting ----------

    fn set_hosting(&mut self, on: bool) {
        self.settings.hosting_enabled = on;
        self.save_settings();
        if on {
            self.start_host();
        } else {
            self.stop_host();
        }
        self.refresh_hosting();
    }

    fn start_host(&mut self) {
        if self.host.is_some() || self.host_starting {
            return;
        }
        self.host_starting = true;
        let ctx = self.ctx.clone();
        let relay_setting = if self.settings.relay_enabled {
            parse_address(&self.settings.relay_address)
        } else {
            None
        };
        if self.settings.relay_enabled && relay_setting.is_none() {
            self.show_error(
                "Adresse du relais invalide : l'accès par Internet est désactivé pour ce partage.",
            );
        }
        let cfg = HostConfig {
            encoder_preference: host::EncoderPreference::Auto,
            device_name: self.settings.device_name.clone(),
            bind: SocketAddr::from(([0, 0, 0, 0], self.settings.host_port)),
            allow_pairing: self.settings.allow_pairing,
            source: SourceKind::Desktop,
            input: InputMode::Inject,
            pairing_timeout: Duration::from_secs(60),
            relay: None, // resolved inside the task below
        };
        self.rt.spawn(async move {
            let relay =
                relay_setting.and_then(|a| tokio::task::block_in_place(|| resolve(&a).ok()));
            let cfg = HostConfig { relay, ..cfg };
            let (tx, mut rx) = mpsc::unbounded_channel();
            let result = host::start(&ctx, cfg, tx).await.map_err(|e| e.to_string());
            let ok = result.is_ok();
            post(UiMsg::HostStarted(result));
            if ok {
                while let Some(ev) = rx.recv().await {
                    post(UiMsg::Host(ev));
                }
            }
        });
    }

    fn start_announcer(&mut self) {
        if let Some(stop) = self.announce_stop.take() {
            stop.set();
        }
        let stop = CancelFlag::new();
        let beacon = Beacon::new(
            &self.settings.device_name,
            self.ctx.identity.fingerprint(),
            self.settings.host_port,
        );
        let flag = stop.clone();
        self.rt.spawn(async move {
            if let Err(e) = discovery::announce(beacon, Duration::from_secs(1), flag).await {
                tracing::warn!(error = %e, "LAN announcement stopped");
            }
        });
        self.announce_stop = Some(stop);
    }

    fn stop_host(&mut self) {
        if let Some(stop) = self.announce_stop.take() {
            stop.set();
        }
        if let Some(req) = self.pairing.take() {
            req.respond(false);
        }
        self.ui.set_host_request_code(s(""));
        self.relay_code.clear();
        self.host_peer = None;
        if let Some(h) = self.host.take() {
            self.rt.spawn(h.shutdown());
        }
        if self.client.as_ref().is_none_or(|c| !c.connected) {
            self.ui.set_stats(model(Vec::new()));
            self.clear_link();
        }
    }

    fn on_host_event(&mut self, ev: HostEvent) {
        match ev {
            HostEvent::Listening(_) | HostEvent::Paired { .. } => self.refresh_trusted(),
            HostEvent::RelayRegistered { code, .. } => {
                self.relay_code = code.display();
                self.refresh_hosting();
            }
            HostEvent::PairingRequest(req) => {
                if self.pairing.is_some() {
                    // One request at a time; the other device can retry.
                    req.respond(false);
                    return;
                }
                self.ui.set_host_request_name(s(&req.peer_name));
                self.ui.set_host_request_code(s(&req.code));
                self.ui.window().request_redraw();
                self.pairing = Some(req);
            }
            HostEvent::PairingCancelled { id, .. } => {
                if self.pairing.as_ref().is_some_and(|p| p.id == id) {
                    self.pairing = None;
                    self.ui.set_host_request_code(s(""));
                }
            }
            HostEvent::SessionStarted {
                peer_name, encoder, ..
            } => {
                if self.client.as_ref().is_none_or(|c| !c.connected) {
                    self.clear_link();
                }
                self.host_peer = Some(peer_name);
                self.host_encoder = encoder;
                self.refresh_hosting();
                self.refresh_trusted();
            }
            HostEvent::Stats(st) => {
                if self.client.as_ref().is_none_or(|c| !c.connected) {
                    self.ui
                        .set_stats_title(s("SESSION EN COURS (CET ORDINATEUR EST PARTAGÉ)"));
                    self.ui
                        .set_stats(model(host_stat_lines(&st, &self.host_encoder)));
                    self.push_link(st.bitrate_mbps, st.rtt_ms);
                }
            }
            HostEvent::SessionEnded { peer_name, reason } => {
                tracing::info!(%peer_name, %reason, "hosted session ended");
                self.host_peer = None;
                self.refresh_hosting();
                if self.client.as_ref().is_none_or(|c| !c.connected) {
                    self.ui.set_stats(model(Vec::new()));
                    self.clear_link();
                }
            }
            HostEvent::Warning(w) => self.show_error(w),
        }
    }

    // ---------- Client ----------

    fn find_target(&self, id: &str) -> Option<Target> {
        let display = 0;
        if let Some(hex) = id.strip_prefix("saved:") {
            let fp = Fingerprint::from_hex(hex)?;
            let c = self
                .settings
                .computers
                .iter()
                .find(|c| c.fingerprint == fp)?;
            // A fresher LAN address for the same (pinned) identity wins.
            let address = self
                .discovered
                .get(&fp)
                .filter(|(_, seen)| seen.elapsed() < DISCOVERY_TTL)
                .map_or_else(|| c.address.clone(), |(h, _)| h.addr.to_string());
            return Some(Target {
                name: c.name.clone(),
                address,
                pinned: Some(fp),
                display,
                relay_code: None,
            });
        }
        if let Some(hex) = id.strip_prefix("lan:") {
            let fp = Fingerprint::from_hex(hex)?;
            let (h, _) = self.discovered.get(&fp)?;
            // Beacons are unauthenticated: never pin from a beacon, always pair.
            return Some(Target {
                name: h.name.clone(),
                address: h.addr.to_string(),
                pinned: None,
                display,
                relay_code: None,
            });
        }
        None
    }

    fn connect_to(&mut self, target: Target) {
        if self.client.is_some() {
            return;
        }
        self.next_session += 1;
        let session = self.next_session;
        self.ui.set_error_text(s(""));
        self.ui.set_client_code(s(""));
        self.ui
            .set_connecting_text(s(format!("Connexion à « {} »", target.name)));
        self.ui.set_connecting(true);
        let address = target.address.clone();
        self.rt.spawn(async move {
            let result =
                tokio::task::spawn_blocking(move || resolve(&address).map_err(|e| e.to_string()))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
            post(UiMsg::Resolved { session, result });
        });
        self.client = Some(ClientSession {
            id: session,
            handle: None,
            target,
            connected: false,
            displays: Vec::new(),
            reconnect_display: None,
            foreground: true,
            relmouse: RelativeMouse::new(),
            #[cfg(windows)]
            keyboard: None,
        });
    }

    fn on_resolved(&mut self, session: u64, result: Result<SocketAddr, String>) {
        let Some(c) = self.client.as_mut().filter(|c| c.id == session) else {
            return;
        };
        let addr = match result {
            Ok(a) => a,
            Err(e) => {
                self.client = None;
                self.ui.set_connecting(false);
                self.show_error(error_text(&format!("cannot resolve: {e}")));
                return;
            }
        };
        let cfg = ClientConfig {
            decoder_preference: client::DecoderPreference::Auto,
            plan: match c.target.relay_code {
                Some(code) => client::ConnectPlan::Relay { relay: addr, code },
                None => client::ConnectPlan::Direct(addr),
            },
            policy: c
                .target
                .pinned
                .map_or(ServerPolicy::Pairing, ServerPolicy::Pinned),
            device_name: self.settings.device_name.clone(),
            request: self.settings.stream_request(c.target.display),
            // A JSON report of every session lands in the data folder;
            // the path is logged (the core logs again once written).
            session_export: Some({
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                let path = self
                    .ctx
                    .paths
                    .config_dir
                    .join("sessions")
                    .join(format!("session-{stamp}.json"));
                tracing::info!(path = %path.display(), "session export will be written here");
                path
            }),
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        self.rt.spawn(async move {
            while let Some(event) = rx.recv().await {
                post(UiMsg::Client { session, event });
            }
        });
        let slot = self.frames.clone();
        let weak = self.ui.as_weak();
        let on_frame = Box::new(move |f: client::DecodedFrame<'_>| {
            let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(f.width, f.height);
            buf.make_mut_bytes().copy_from_slice(f.rgba);
            if let Ok(mut g) = slot.frame.lock() {
                *g = Some(buf);
            }
            if !slot.pending.swap(true, Ordering::AcqRel) {
                let slot = slot.clone();
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    slot.pending.store(false, Ordering::Release);
                    let Some(buf) = slot.frame.lock().ok().and_then(|mut g| g.take()) else {
                        return;
                    };
                    if !ui.get_in_session() {
                        return;
                    }
                    let (w, h) = (buf.width() as i32, buf.height() as i32);
                    if ui.get_stream_width() != w || ui.get_stream_height() != h {
                        ui.set_stream_width(w);
                        ui.set_stream_height(h);
                    }
                    ui.set_frame(Image::from_rgba8(buf));
                    ui.set_waiting_frame(false);
                });
            }
        });
        c.handle = Some(client::start(
            self.rt.handle(),
            self.ctx.identity.clone(),
            cfg,
            tx,
            on_frame,
        ));
    }

    fn on_client_event(&mut self, session: u64, ev: ClientEvent) {
        if self.client.as_ref().is_none_or(|c| c.id != session) {
            return;
        }
        match ev {
            ClientEvent::Connecting => {}
            ClientEvent::PairingCode(code) => self.ui.set_client_code(s(code)),
            ClientEvent::Reconnecting {
                attempt,
                delay_ms,
                reason,
            } => {
                // The session stays on screen (frozen last frame); only
                // the banner changes. `Disconnected` still ends it all.
                tracing::info!(attempt, delay_ms, %reason, "reconnecting");
                self.ui.set_reconnecting(true);
                self.ui.set_reconnecting_text(s(format!(
                    "Connexion perdue — reconnexion dans {} s (tentative {attempt})…",
                    delay_ms.div_ceil(1000)
                )));
            }
            ClientEvent::Reconnected => {
                self.ui.set_reconnecting(false);
            }
            ClientEvent::Connected {
                host_name,
                host_fingerprint,
                params,
                displays,
                newly_paired,
                decoder,
            } => {
                self.client_decoder = decoder;
                self.clear_link();
                let Some(c) = self.client.as_mut() else {
                    return;
                };
                c.connected = true;
                c.displays = displays.clone();
                c.target.pinned = Some(host_fingerprint);
                c.target.name = host_name.clone();
                let saved = SavedComputer {
                    name: host_name.clone(),
                    address: c.target.address.clone(),
                    fingerprint: host_fingerprint,
                };
                let display = c.target.display;
                #[cfg(windows)]
                {
                    if let Some(handle) = c.handle.as_ref() {
                        let sender = handle.input_sender();
                        match ruststream_input::windows::KeyboardCapture::install(
                            move |ev| match ev {
                                ruststream_input::windows::HookEvent::Input(e) => sender.send(e),
                                ruststream_input::windows::HookEvent::Escape => {
                                    post(UiMsg::KeyboardEscape)
                                }
                            },
                        ) {
                            Ok(k) => {
                                k.set_active(true);
                                c.keyboard = Some(k);
                            }
                            Err(e) => tracing::warn!(error = %e, "keyboard capture unavailable"),
                        }
                    }
                }
                let _ = newly_paired;
                self.settings.upsert_computer(saved);
                self.save_settings();
                let ui = &self.ui;
                ui.set_reconnecting(false);
                ui.set_connecting(false);
                ui.set_client_code(s(""));
                ui.set_session_title(s(&host_name));
                ui.set_stream_width(params.width as i32);
                ui.set_stream_height(params.height as i32);
                ui.set_waiting_frame(true);
                ui.set_capture_paused(false);
                let names: Vec<SharedString> = if displays.len() > 1 {
                    (1..=displays.len())
                        .map(|i| s(format!("Écran {i}")))
                        .collect()
                } else {
                    Vec::new()
                };
                ui.set_remote_displays(model(names));
                ui.set_remote_display(
                    displays
                        .iter()
                        .position(|d| d.index == params.display)
                        .unwrap_or(display as usize) as i32,
                );
                ui.set_stats_title(s("SESSION EN COURS"));
                ui.set_in_session(true);
                self.refresh_computers();
            }
            ClientEvent::SessionChanged(p) => {
                self.ui.set_stream_width(p.width as i32);
                self.ui.set_stream_height(p.height as i32);
            }
            ClientEvent::CursorMoved { x, y, visible } => {
                let ui = &self.ui;
                ui.set_remote_cursor_x(f32::from(x) / f32::from(ABS_MAX));
                ui.set_remote_cursor_y(f32::from(y) / f32::from(ABS_MAX));
                ui.set_remote_cursor_visible(visible);
            }
            ClientEvent::CursorShape {
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba,
            } => {
                // The message was validated on the control stream, so the
                // buffer always matches the declared dimensions.
                let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
                buf.make_mut_bytes().copy_from_slice(&rgba);
                let ui = &self.ui;
                ui.set_cursor_image(Image::from_rgba8(buf));
                ui.set_remote_cursor_w(width as f32);
                ui.set_remote_cursor_h(height as f32);
                ui.set_remote_cursor_hotspot_x(hotspot_x as f32);
                ui.set_remote_cursor_hotspot_y(hotspot_y as f32);
            }
            ClientEvent::Stats(st) => {
                self.ui
                    .set_stats(model(session_stat_lines(&st, &self.client_decoder)));
                self.push_link(st.bitrate_mbps, st.rtt_ms);
            }
            ClientEvent::Disconnected {
                reason,
                error,
                rejected,
            } => {
                let Some(c) = self.client.take() else { return };
                self.end_session_ui();
                if let Some(display) = c.reconnect_display {
                    let mut target = c.target;
                    target.display = display;
                    self.connect_to(target);
                    return;
                }
                if let Some(r) = rejected {
                    self.show_error(reject_text(r));
                } else if error {
                    self.show_error(error_text(&reason));
                } else if c.connected
                    && (reason.starts_with("host") || reason.contains("closed by peer"))
                {
                    self.show_error(format!(
                        "Session terminée par l'autre ordinateur ({reason})."
                    ));
                }
            }
        }
    }

    fn end_session_ui(&mut self) {
        self.unlock_pointer();
        let ui = &self.ui;
        if ui.get_fullscreen() {
            ui.window().set_fullscreen(false);
            ui.set_fullscreen(false);
        }
        ui.set_in_session(false);
        ui.set_connecting(false);
        ui.set_reconnecting(false);
        ui.set_client_code(s(""));
        ui.set_capture_paused(false);
        ui.set_remote_cursor_visible(false);
        ui.set_frame(Image::default());
        ui.set_stats(model(Vec::new()));
        ui.set_remote_displays(model(Vec::new()));
        self.clear_link();
        self.refresh_computers();
    }

    fn send_input(&self, ev: InputEvent) {
        if let Some(c) = self.client.as_ref().filter(|c| c.connected)
            && let Some(h) = c.handle.as_ref()
        {
            h.send_input(ev);
        }
    }

    // ---------- Relative mouse (pointer lock) ----------

    /// The streamed image's rectangle inside the window, in logical
    /// pixels: the session view fills the window and the image is
    /// letterboxed, exactly as the Slint layout computes it.
    /// (Only consumed by the Windows pointer-lock helpers.)
    #[cfg_attr(not(windows), allow(dead_code))]
    fn stream_image_rect(&self) -> Option<(f32, f32, f32, f32)> {
        let sf = self.ui.window().scale_factor().max(0.01);
        let size = self.ui.window().size();
        let (lw, lh) = (size.width as f32 / sf, size.height as f32 / sf);
        let (sw, sh) = (
            self.ui.get_stream_width() as f32,
            self.ui.get_stream_height() as f32,
        );
        if sw < 1.0 || sh < 1.0 || lw < 1.0 || lh < 1.0 {
            return None;
        }
        let fit = (lw / sw).min(lh / sh);
        let (iw, ih) = (sw * fit, sh * fit);
        Some(((lw - iw) / 2.0, (lh - ih) / 2.0, iw, ih))
    }

    /// The native window handle as an `isize` (Windows only), extracted
    /// the same way as for the title-bar styling.
    #[cfg(windows)]
    fn hwnd(&self) -> Option<isize> {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let handle = self.ui.window().window_handle();
        match handle.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(w)) => Some(w.hwnd.get()),
            _ => None,
        }
    }

    /// Engages relative-mouse mode: the local pointer is hidden (Slint
    /// property), confined to the streamed image and centred; motion is
    /// then forwarded as relative deltas. Release is the existing
    /// escape chord (Ctrl+Alt+Shift+Q, via `keyboard_escape`), focus
    /// loss, or the end of the session.
    ///
    /// On non-Windows builds there is no warp/confinement (the state
    /// machine still runs, so deltas follow the pointer until it reaches
    /// a window edge): the desktop app targets Windows, this is only a
    /// development-build fallback.
    fn lock_pointer(&mut self) {
        let Some(c) = self.client.as_mut().filter(|c| c.connected) else {
            return;
        };
        if c.relmouse.is_locked() {
            return;
        }
        c.relmouse.lock();
        self.ui.set_relative_locked(true);
        #[cfg(windows)]
        if let (Some(hwnd), Some((x, y, w, h))) = (self.hwnd(), self.stream_image_rect()) {
            let sf = self.ui.window().scale_factor();
            let p = |v: f32| (v * sf).round() as i32;
            let _ = ruststream_input::windows::confine_cursor(hwnd, p(x), p(y), p(x + w), p(y + h));
            let _ = ruststream_input::windows::warp_cursor(hwnd, p(x + w / 2.0), p(y + h / 2.0));
        }
    }

    fn unlock_pointer(&mut self) {
        if let Some(c) = self.client.as_mut() {
            c.relmouse.unlock();
        }
        if self.ui.get_relative_locked() {
            self.ui.set_relative_locked(false);
        }
        #[cfg(windows)]
        ruststream_input::windows::release_cursor();
    }

    /// Warps the OS pointer back to the image centre after a relative
    /// delta was sent (the state machine's contract: the warp's own
    /// event lands on the centre and counts as no movement).
    fn warp_pointer_to_centre(&self) {
        #[cfg(windows)]
        if let (Some(hwnd), Some((x, y, w, h))) = (self.hwnd(), self.stream_image_rect()) {
            let sf = self.ui.window().scale_factor();
            let p = |v: f32| (v * sf).round() as i32;
            let _ = ruststream_input::windows::warp_cursor(hwnd, p(x + w / 2.0), p(y + h / 2.0));
        }
    }

    /// Pointer motion over the stream area: `(x, y)` in logical pixels
    /// inside the `w`×`h` image. Absolute mode forwards a normalised
    /// position; relative mode forwards deltas (scaled to physical
    /// pixels, the unit `SendInput` expects) and re-centres the pointer.
    fn stream_pointer(&mut self, x: f32, y: f32, w: f32, h: f32) {
        let locked = self
            .client
            .as_ref()
            .is_some_and(|c| c.connected && c.relmouse.is_locked());
        if locked {
            let delta = self
                .client
                .as_mut()
                .and_then(|c| c.relmouse.on_move(x, y, w, h));
            if let Some((dx, dy)) = delta {
                let sf = self.ui.window().scale_factor();
                self.send_input(InputEvent::MouseMoveRel {
                    dx: (dx as f32 * sf).round() as i32,
                    dy: (dy as f32 * sf).round() as i32,
                });
                self.warp_pointer_to_centre();
            }
        } else {
            let n = |v: f32, max: f32| -> u16 {
                if max <= 1.0 || !v.is_finite() {
                    return 0;
                }
                ((v / max).clamp(0.0, 1.0) * f32::from(ABS_MAX)).round() as u16
            };
            self.send_input(InputEvent::MouseMoveAbs {
                x: n(x, w),
                y: n(y, h),
            });
        }
    }

    /// Mouse buttons over the stream area. A press while capture is
    /// active engages the pointer lock (the press itself is still
    /// forwarded, like a click into the remote application).
    fn stream_button(&mut self, b: i32, down: bool) {
        let button = match b {
            0 => MouseButton::Left,
            1 => MouseButton::Right,
            2 => MouseButton::Middle,
            3 => MouseButton::X1,
            4 => MouseButton::X2,
            _ => return,
        };
        if down && !self.ui.get_capture_paused() {
            self.lock_pointer();
        }
        self.send_input(InputEvent::MouseButton { button, down });
    }

    fn keyboard_escape(&mut self) {
        #[cfg(windows)]
        if let Some(k) = self.client.as_ref().and_then(|c| c.keyboard.as_ref()) {
            k.set_active(false);
        }
        self.unlock_pointer();
        self.send_input(InputEvent::ReleaseAll);
        self.ui.set_capture_paused(true);
        if self.ui.get_fullscreen() {
            self.ui.window().set_fullscreen(false);
            self.ui.set_fullscreen(false);
        }
    }

    fn resume_capture(&mut self) {
        #[cfg(windows)]
        if let Some(k) = self.client.as_ref().and_then(|c| c.keyboard.as_ref()) {
            k.set_active(true);
        }
        self.ui.set_capture_paused(false);
    }

    /// Periodic housekeeping (250 ms): focus loss, LAN list expiry.
    fn tick(&mut self, n: u64) {
        #[cfg(windows)]
        {
            let fg = ruststream_input::windows::foreground_is_ours();
            let mut lost_focus = false;
            if let Some(c) = self.client.as_mut().filter(|c| c.connected) {
                lost_focus = c.foreground && !fg;
                c.foreground = fg;
            }
            if lost_focus {
                // Keys held while switching away must not stay pressed remotely.
                self.send_input(InputEvent::ReleaseAll);
                self.unlock_pointer();
            }
        }
        if n.is_multiple_of(8) {
            let before = self.discovered.len();
            self.discovered
                .retain(|_, (_, seen)| seen.elapsed() < DISCOVERY_TTL * 3);
            if before != self.discovered.len() || n.is_multiple_of(16) {
                self.refresh_computers();
            }
        }
    }

    fn on_msg(&mut self, msg: UiMsg) {
        match msg {
            UiMsg::HostStarted(Ok(handle)) => {
                self.host_starting = false;
                if self.settings.hosting_enabled {
                    handle.set_allow_pairing(self.settings.allow_pairing);
                    self.host = Some(handle);
                    self.start_announcer();
                } else {
                    self.rt.spawn(handle.shutdown());
                }
                self.refresh_hosting();
            }
            UiMsg::HostStarted(Err(e)) => {
                self.host_starting = false;
                self.settings.hosting_enabled = false;
                self.save_settings();
                self.refresh_hosting();
                self.show_error(format!(
                    "Impossible de partager cet ordinateur : {e}. Le port UDP {} est peut-être déjà utilisé.",
                    self.settings.host_port
                ));
            }
            UiMsg::Host(ev) => self.on_host_event(ev),
            UiMsg::Discovered(h) => {
                let is_new = !self.discovered.contains_key(&h.fingerprint);
                self.discovered.insert(h.fingerprint, (h, Instant::now()));
                if is_new {
                    self.refresh_computers();
                }
            }
            UiMsg::Resolved { session, result } => self.on_resolved(session, result),
            UiMsg::Client { session, event } => self.on_client_event(session, event),
            UiMsg::KeyboardEscape => self.keyboard_escape(),
            UiMsg::UpdateChecked(result) => self.on_update_checked(result),
            UiMsg::UpdateInstalled(result) => self.on_update_installed(result),
        }
    }

    // ---------- Self-update ----------

    /// Checks the published GitHub releases for a newer version. Runs
    /// on a plain thread (blocking HTTP), posts the result back.
    fn check_update(&mut self, manual: bool) {
        if self.update_checking {
            return;
        }
        self.update_checking = true;
        self.update_manual = manual;
        self.ui.set_update_busy(true);
        if manual {
            self.ui.set_update_note(s("Vérification des mises à jour…"));
        }
        std::thread::spawn(move || {
            if !manual {
                // Let the window settle before the startup check.
                std::thread::sleep(Duration::from_secs(4));
            }
            let result = semver::Version::parse(env!("CARGO_PKG_VERSION"))
                .map_err(|e| e.to_string())
                .and_then(|current| update::check(&current).map_err(|e| format!("{e:#}")));
            post(UiMsg::UpdateChecked(result));
        });
    }

    fn on_update_checked(&mut self, result: Result<Option<update::UpdateInfo>, String>) {
        self.update_checking = false;
        self.ui.set_update_busy(false);
        match result {
            Ok(Some(info)) => {
                self.ui.set_update_version(s(format!("v{}", info.version)));
                self.ui.set_update_note(s(""));
                self.update = Some(info);
            }
            Ok(None) => {
                self.update = None;
                self.ui.set_update_version(s(""));
                if self.update_manual {
                    self.ui.set_update_note(s(format!(
                        "Vous êtes à jour (RustStream {}).",
                        env!("CARGO_PKG_VERSION")
                    )));
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "update check failed");
                if self.update_manual {
                    self.ui
                        .set_update_note(s(format!("Échec de la vérification : {e}")));
                }
            }
        }
    }

    fn install_update(&mut self) {
        let Some(info) = self.update.take() else {
            return;
        };
        self.ui.set_update_busy(true);
        self.ui
            .set_update_note(s("Téléchargement de la mise à jour…"));
        std::thread::spawn(move || {
            let result = update::download_and_install(&info).map_err(|e| format!("{e:#}"));
            post(UiMsg::UpdateInstalled(result));
        });
    }

    fn on_update_installed(&mut self, result: Result<String, String>) {
        self.ui.set_update_busy(false);
        match result {
            Ok(note) => {
                self.ui.set_update_note(s(note));
                self.ui.set_update_version(s(""));
                // The installer is running and replaces this build;
                // exit so no file stays locked.
                std::process::exit(0);
            }
            Err(e) => {
                self.ui
                    .set_update_note(s(format!("Échec de la mise à jour : {e}")));
            }
        }
    }

    fn dismiss_update(&mut self) {
        self.update = None;
        self.ui.set_update_version(s(""));
        self.ui.set_update_note(s(""));
    }
}

fn wire_callbacks(ui: &AppWindow) {
    ui.on_set_hosting(|on| {
        with_app(|a| a.set_hosting(on));
    });
    ui.on_check_update(|| {
        with_app(|a| a.check_update(true));
    });
    ui.on_install_update(|| {
        with_app(|a| a.install_update());
    });
    ui.on_dismiss_update(|| {
        with_app(|a| a.dismiss_update());
    });
    ui.on_set_allow_pairing(|v| {
        with_app(|a| {
            a.settings.allow_pairing = v;
            a.save_settings();
            if let Some(h) = &a.host {
                h.set_allow_pairing(v);
            }
            a.ui.set_allow_pairing(v);
        });
    });
    ui.on_set_audio_enabled(|v| {
        with_app(|a| {
            a.settings.audio_enabled = v;
            a.save_settings();
            a.ui.set_audio_enabled(v);
        });
    });
    ui.on_set_relay_enabled(|v| {
        with_app(|a| {
            a.settings.relay_enabled = v;
            a.save_settings();
            a.ui.set_relay_enabled(v);
        });
    });
    ui.on_set_relay_address(|text| {
        with_app(|a| {
            a.settings.relay_address = text.trim().to_string();
            a.save_settings();
        });
    });
    ui.on_stop_host_session(|| {
        with_app(|a| {
            if let Some(h) = &a.host {
                h.end_session();
            }
        });
    });
    ui.on_answer_pairing(|accept| {
        with_app(|a| {
            if let Some(req) = a.pairing.take() {
                req.respond(accept);
            }
            a.ui.set_host_request_code(s(""));
        });
    });
    ui.on_revoke(|id| {
        with_app(|a| {
            if let Some(fp) = Fingerprint::from_hex(&id) {
                let r = a.ctx.trusted_clients.lock().map(|mut t| t.revoke(&fp));
                if let Ok(Err(e)) = r {
                    a.show_error(format!("Révocation impossible : {e}"));
                }
            }
            a.refresh_trusted();
        });
    });
    ui.on_rename_device(|name| {
        with_app(|a| {
            let name = name.trim();
            if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
                a.show_error("Nom invalide (1 à 64 caractères).");
                a.ui.set_device_name(s(&a.settings.device_name));
                return;
            }
            a.settings.device_name = name.to_string();
            a.save_settings();
            a.ui.set_device_name(s(name));
            if a.host.is_some() {
                a.start_announcer();
            }
        });
    });
    ui.on_set_dark(|v| {
        with_app(|a| {
            a.settings.theme = if v { ThemePref::Dark } else { ThemePref::Light };
            a.save_settings();
            a.ui.set_dark(v);
            a.ui.invoke_apply_theme();
            style_title_bar(&a.ui, v);
        });
    });
    ui.on_set_animations(|v| {
        with_app(|a| {
            a.settings.animations = v;
            a.save_settings();
            a.ui.set_animations(v);
        });
    });
    ui.on_set_profile(|p| {
        with_app(|a| {
            a.settings.profile = match p {
                1 => Profile::Performance,
                2 => Profile::Quality,
                _ => Profile::Auto,
            };
            a.settings.advanced = None;
            a.save_settings();
            a.ui.set_profile(p);
            a.ui.set_advanced(false);
        });
    });
    ui.on_set_advanced(|on, fps, mbps| {
        with_app(|a| {
            a.settings.advanced = on.then(|| Advanced {
                fps: u16::try_from(fps.clamp(1, 360)).unwrap_or(60),
                bitrate_kbps: u32::try_from(mbps.clamp(1, 2000)).unwrap_or(20) * 1000,
            });
            a.save_settings();
            a.ui.set_advanced(on);
        });
    });
    ui.on_connect(|id| {
        with_app(|a| match a.find_target(&id) {
            Some(t) => a.connect_to(t),
            None => a.show_error("Cet ordinateur n'est plus disponible."),
        });
    });
    ui.on_add_computer(|text, code_text| {
        with_app(|a| {
            let code_text = code_text.trim();
            if !code_text.is_empty() {
                // Internet connection: the address field names the relay,
                // falling back to the relay configured in Settings.
                use ruststream_core::protocol::rendezvous::SessionCode;
                let Some(code) = SessionCode::normalize(code_text) else {
                    a.show_error("Code de session invalide (6 caractères, ex. ABC-123).");
                    return;
                };
                let relay = if text.trim().is_empty() {
                    a.settings.relay_address.clone()
                } else {
                    text.to_string()
                };
                match parse_address(&relay) {
                    Some(address) => a.connect_to(Target {
                        name: format!("Session {code}"),
                        address,
                        pinned: None,
                        display: 0,
                        relay_code: Some(code),
                    }),
                    None => a.show_error(
                        "Adresse du relais invalide ou absente (à configurer dans les Paramètres).",
                    ),
                }
                return;
            }
            match parse_address(&text) {
                Some(address) => a.connect_to(Target {
                    name: address.clone(),
                    address,
                    pinned: None,
                    display: 0,
                    relay_code: None,
                }),
                None => a.show_error("Adresse invalide. Exemple : 192.168.1.20 ou mon-pc.local"),
            }
        });
    });
    ui.on_remove_computer(|id| {
        with_app(|a| {
            if let Some(fp) = id.strip_prefix("saved:").and_then(Fingerprint::from_hex) {
                a.settings.remove_computer(&fp);
                a.save_settings();
                a.refresh_computers();
            }
        });
    });
    ui.on_cancel_connect(|| {
        with_app(|a| {
            match a.client.as_ref().and_then(|c| c.handle.as_ref()) {
                Some(h) => h.disconnect(),
                None => {
                    // Still resolving the address: just forget the attempt.
                    a.client = None;
                    a.end_session_ui();
                }
            }
        });
    });
    ui.on_confirm_pairing(|same| {
        with_app(|a| {
            if let Some(c) = a.client.as_ref()
                && let Some(h) = c.handle.as_ref()
            {
                h.confirm_pairing(same);
                if same {
                    a.ui.set_connecting_text(s(format!(
                        "Autorisez la connexion sur « {} »",
                        c.target.name
                    )));
                }
            }
            a.ui.set_client_code(s(""));
        });
    });
    ui.on_disconnect(|| {
        with_app(|a| {
            if let Some(h) = a.client.as_ref().and_then(|c| c.handle.as_ref()) {
                h.disconnect();
            }
        });
    });
    ui.on_toggle_fullscreen(|| {
        with_app(|a| {
            let v = !a.ui.get_fullscreen();
            a.ui.window().set_fullscreen(v);
            a.ui.set_fullscreen(v);
        });
    });
    ui.on_select_display(|i| {
        with_app(|a| {
            let Some(c) = a.client.as_mut().filter(|c| c.connected) else {
                return;
            };
            let Some(d) = usize::try_from(i).ok().and_then(|i| c.displays.get(i)) else {
                return;
            };
            if d.index == c.target.display {
                return;
            }
            c.reconnect_display = Some(d.index);
            if let Some(h) = c.handle.as_ref() {
                h.disconnect();
            }
        });
    });
    ui.on_dismiss_error(|| {
        with_app(|a| a.ui.set_error_text(s("")));
    });
    ui.on_stream_pointer(|x, y, w, h| {
        with_app(|a| a.stream_pointer(x, y, w, h));
    });
    ui.on_stream_button(|b, down| {
        with_app(|a| a.stream_button(b, down));
    });
    ui.on_stream_wheel(|dx, dy| {
        // Slint reports 60 logical px per wheel line; Windows uses 120 units.
        let conv = |v: f32| {
            (v * 2.0)
                .round()
                .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
        };
        let (dx, dy) = (conv(dx), conv(dy));
        if dx != 0 || dy != 0 {
            with_app(|a| a.send_input(InputEvent::Wheel { dx, dy }));
        }
    });
    ui.on_resume_capture(|| {
        with_app(|a| a.resume_capture());
    });
}

fn main() -> anyhow::Result<()> {
    ruststream_core::init_platform();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,quinn=warn".into()),
        )
        .init();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .thread_name("rs-engine")
        .enable_all()
        .build()?;
    let paths = Paths::user_default()?;
    let protector = ruststream_core::default_protector();
    let ctx = AppContext::load(paths, protector.as_ref())?;
    let settings = Settings::load(&ctx.paths.settings()).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "settings unreadable, using defaults");
        Settings::default()
    });

    let ui = AppWindow::new()?;
    wire_callbacks(&ui);

    #[cfg(windows)]
    let gpus: Vec<SharedString> = {
        // DXGI can list the same adapter once per output: deduplicate.
        let mut list = ruststream_core::gpus().unwrap_or_default();
        list.retain(|g| !g.software);
        list.dedup_by(|a, b| a.name == b.name && a.vendor == b.vendor);
        list
    }
    .into_iter()
    .map(|g| {
        let family = g
            .vendor
            .encoder_family()
            .map(|f| format!(" — {f} détecté (encodage matériel pas encore pris en charge)"))
            .unwrap_or_default();
        s(format!("{}{family}", g.name))
    })
    .collect();
    #[cfg(not(windows))]
    let gpus: Vec<SharedString> = Vec::new();
    ui.set_gpus(model(gpus));
    ui.set_encoder_text(s("Encodage et décodage H.264 matériels via Media Foundation si disponibles, avec repli logiciel OpenH264. Les statistiques affichent les codecs sélectionnés."));

    // LAN discovery listener.
    let discovery_stop = CancelFlag::new();
    {
        let stop = discovery_stop.clone();
        rt.spawn(async move {
            let (tx, mut rx) = mpsc::channel(32);
            let listener = tokio::spawn(discovery::listen(tx, stop));
            while let Some(h) = rx.recv().await {
                post(UiMsg::Discovered(h));
            }
            if let Ok(Err(e)) = listener.await {
                tracing::warn!(error = %e, "LAN discovery unavailable");
            }
        });
    }

    let hosting = settings.hosting_enabled;
    APP.with(|cell| {
        *cell.borrow_mut() = Some(App {
            ui: ui.clone_strong(),
            rt,
            ctx,
            settings,
            host: None,
            host_starting: false,
            announce_stop: None,
            pairing: None,
            host_peer: None,
            relay_code: String::new(),
            host_encoder: String::new(),
            client_decoder: String::new(),
            discovered: HashMap::new(),
            discovery_stop,
            client: None,
            next_session: 0,
            update: None,
            update_checking: false,
            update_manual: false,
            link: LinkHistory::default(),
            frames: Arc::new(FrameSlot {
                frame: Mutex::new(None),
                pending: AtomicBool::new(false),
            }),
        });
    });
    ui.set_app_version(s(env!("CARGO_PKG_VERSION")));
    with_app(|a| {
        a.refresh_all();
        if hosting {
            a.start_host();
        }
        a.check_update(false);
    });

    let timer = slint::Timer::default();
    let mut n = 0u64;
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(250),
        move || {
            n += 1;
            with_app(|a| {
                if n == 1 {
                    // The native window exists once the event loop runs.
                    style_title_bar(&a.ui, a.settings.theme == ThemePref::Dark);
                }
                a.tick(n);
            });
        },
    );

    ui.run()?;
    drop(timer);

    // Orderly shutdown: end the session, stop hosting, release the runtime.
    if let Some(mut app) = APP.with(|cell| cell.borrow_mut().take()) {
        if let Some(c) = app.client.take()
            && let Some(h) = c.handle
        {
            h.disconnect();
        }
        app.discovery_stop.set();
        if let Some(stop) = app.announce_stop.take() {
            stop.set();
        }
        if let Some(h) = app.host.take() {
            app.rt.block_on(async {
                let _ = tokio::time::timeout(Duration::from_secs(3), h.shutdown()).await;
            });
        }
        app.rt.shutdown_timeout(Duration::from_secs(2));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparkline_needs_two_samples() {
        let mut q = VecDeque::new();
        assert_eq!(sparkline_path(&q), "");
        q.push_back(3.0);
        assert_eq!(sparkline_path(&q), "");
    }

    #[test]
    fn sparkline_spans_viewbox() {
        let q: VecDeque<f64> = [0.0, 5.0, 10.0].into_iter().collect();
        let p = sparkline_path(&q);
        assert!(p.starts_with("M0.0 26.0 C"), "{p}");
        assert!(p.ends_with(" 100.0 3.0"), "{p}");
        let flat: VecDeque<f64> = [0.0, 0.0].into_iter().collect();
        assert_eq!(
            sparkline_path(&flat),
            "M0.0 26.0 C16.7 26.0 83.3 26.0 100.0 26.0"
        );
    }

    #[test]
    fn link_history_is_bounded_and_sanitised() {
        let mut h = LinkHistory::default();
        for i in 0..100 {
            h.push(f64::from(i), f64::NAN);
        }
        assert_eq!(h.bitrate.len(), LINK_HISTORY_LEN);
        assert_eq!(h.bitrate.back(), Some(&99.0));
        assert!(h.rtt.iter().all(|v| *v == 0.0));
    }
}

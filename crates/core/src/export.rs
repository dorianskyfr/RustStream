//! Structured JSON report of a finished client session.
//!
//! Written by the client supervisor when a session ends and an export
//! path was configured (CLI `--export-session`, or the desktop app's
//! `sessions` folder). It is a local diagnostic artifact — versions,
//! negotiated parameters, final statistics, the *estimated* display
//! latency and the notable events (reconnections) — and is never sent
//! anywhere.

use std::io;
use std::path::Path;

use ruststream_protocol::SessionParams;
use ruststream_telemetry::{SessionStats, Summary};
use serde::Serialize;

/// Version of the export document layout (not the app version).
pub const EXPORT_FORMAT_VERSION: u32 = 1;

/// Final audio counters, mirrored from the client jitter buffer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct AudioStatsExport {
    pub received: u64,
    pub played: u64,
    pub lost: u64,
    pub late: u64,
    pub duplicates: u64,
}

/// One notable moment of the session (connection, reconnection, end).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExportEvent {
    /// Milliseconds after the client was started.
    pub at_ms: u64,
    /// `connected`, `reconnecting`, `reconnected`, `disconnected`, …
    pub kind: String,
    pub detail: String,
}

/// The whole report. Optional sections are absent when the session
/// never reached them (e.g. no `session` when the host was unreachable).
#[derive(Debug, Clone, Serialize)]
pub struct SessionExport {
    pub format_version: u32,
    /// RustStream version of the client that produced the report.
    pub app_version: String,
    pub protocol_version: u16,
    pub client_device: String,
    pub host_name: Option<String>,
    pub host_fingerprint: Option<String>,
    /// `direct` or `relay` — how the host was reached.
    pub path: String,
    /// Wall-clock start of the client (Unix ms).
    pub started_unix_ms: u64,
    pub duration_ms: u64,
    pub end_reason: String,
    /// Negotiated parameters of the (last) established session.
    pub session: Option<SessionParams>,
    /// Final per-second statistics snapshot of the last session.
    pub stats: Option<SessionStats>,
    /// *Estimated* capture → presentation latency over the last
    /// session's final window (see [`crate::clocksync`]); `None` when
    /// no clock estimate was available.
    pub estimated_display_latency_us: Option<Summary>,
    pub audio: Option<AudioStatsExport>,
    /// Successful reconnections after a network loss.
    pub reconnections: u32,
    pub events: Vec<ExportEvent>,
}

impl SessionExport {
    /// Serialises the report as pretty JSON and writes it to `path`,
    /// creating parent directories as needed.
    pub fn write_json(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        std::fs::write(path, json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruststream_protocol::VideoCodec;

    fn synthetic() -> SessionExport {
        SessionExport {
            format_version: EXPORT_FORMAT_VERSION,
            app_version: "1.0.0-rc1".into(),
            protocol_version: 2,
            client_device: "test client".into(),
            host_name: Some("test host".into()),
            host_fingerprint: Some("ab12".into()),
            path: "relay".into(),
            started_unix_ms: 1_767_225_600_000,
            duration_ms: 95_000,
            end_reason: "disconnected".into(),
            session: Some(SessionParams {
                codec: VideoCodec::H264,
                display: 0,
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_kbps: 20_000,
                audio: true,
            }),
            stats: Some(SessionStats {
                width: 1920,
                height: 1080,
                fps: 59.8,
                bitrate_mbps: 18.5,
                rtt_ms: 12.0,
                lost_packets: 3,
                frames_dropped: 7,
                ..SessionStats::default()
            }),
            estimated_display_latency_us: Some(Summary {
                count: 300,
                min: 18_000,
                p50: 24_000,
                p95: 31_000,
                p99: 35_000,
                max: 40_000,
                mean: 25_000.0,
            }),
            audio: Some(AudioStatsExport {
                received: 4_700,
                played: 4_690,
                lost: 8,
                late: 2,
                duplicates: 0,
            }),
            reconnections: 1,
            events: vec![
                ExportEvent {
                    at_ms: 800,
                    kind: "connected".into(),
                    detail: "test host".into(),
                },
                ExportEvent {
                    at_ms: 60_000,
                    kind: "reconnecting".into(),
                    detail: "attempt 1: connection timed out".into(),
                },
                ExportEvent {
                    at_ms: 63_500,
                    kind: "reconnected".into(),
                    detail: String::new(),
                },
            ],
        }
    }

    #[test]
    fn serialises_the_expected_shape() {
        let export = synthetic();
        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&export).expect("serialise"))
                .expect("valid json");
        assert_eq!(value["format_version"], 1);
        assert_eq!(value["app_version"], "1.0.0-rc1");
        assert_eq!(value["path"], "relay");
        assert_eq!(value["session"]["width"], 1920);
        assert_eq!(value["session"]["audio"], true);
        assert_eq!(value["stats"]["frames_dropped"], 7);
        assert_eq!(value["estimated_display_latency_us"]["p50"], 24_000);
        assert_eq!(value["audio"]["lost"], 8);
        assert_eq!(value["reconnections"], 1);
        assert_eq!(value["events"][1]["kind"], "reconnecting");
    }

    #[test]
    fn write_json_creates_directories_and_roundtrips() {
        let dir =
            std::env::temp_dir().join(format!("ruststream-export-test-{}", std::process::id()));
        let path = dir.join("nested").join("session.json");
        synthetic().write_json(&path).expect("write");
        let text = std::fs::read_to_string(&path).expect("read back");
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert_eq!(value["host_name"], "test host");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_session_still_exports() {
        let export = SessionExport {
            session: None,
            stats: None,
            estimated_display_latency_us: None,
            audio: None,
            host_name: None,
            host_fingerprint: None,
            events: Vec::new(),
            reconnections: 0,
            ..synthetic()
        };
        let text = serde_json::to_string(&export).expect("serialise");
        assert!(text.contains("\"session\":null"));
    }
}

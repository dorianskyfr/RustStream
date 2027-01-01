# Changelog

All notable changes to RustStream are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.0.0-rc4] - 2027-01-01

Fourth release candidate: rc3's menu fix, plus self-update.

### Added
- **Automatic updates** in the desktop app. On startup (and on
  demand in Settings → About) the app checks the project's published
  GitHub releases — drafts are never listed by the API, so only
  versions a human published are offered. A banner proposes the new
  version; accepting downloads the Windows installer, verifies its
  SHA-256 against the release's `SHA256SUMS.txt` (now attached to
  every release), and launches it silently (per-user install, no
  administrator prompt); the app then closes so the installer can
  replace it. Channel rule: stable builds are only offered stable
  releases, pre-release builds also get newer pre-releases.
- The Settings → About card now shows the real running version
  (it previously displayed a stale "0.1.0" string).

### Fixed
- The rc3 popup-menu fix is included (menus opened from the
  pointer-release callback needed two clicks).

## [1.0.0-rc3] - 2027-01-01

Third release candidate: same feature set as rc2, one interface fix.

### Fixed
- Desktop menus (a computer tile's "…" menu, the computer picker
  dropdown) needed two clicks to open: they were shown from the
  trigger's `clicked` callback, which fires on pointer *release* and
  races the popup's close-on-click-outside handling, so the first
  click was absorbed. Both triggers now open the popup on pointer
  *press* (`Button` gained a `pressed` callback for this). Reported
  from a hands-on test of rc2; the fix is verified by CI compilation
  and awaits a hands-on retest.

## [1.0.0-rc2] - 2027-01-01

Second release candidate: same feature set as rc1; the rc1 tag pointed
at a tree whose Windows CI could not complete. These fixes make the
full CI (format, clippy, tests, build, cargo-deny) pass on Windows.

### Fixed
- Windows CI/release builds: the bundled libopus (via `audiopus_sys`)
  failed to configure under CMake 4.x, whose compatibility with
  `cmake_minimum_required` below 3.5 was removed; `.cargo/config.toml`
  now sets `CMAKE_POLICY_VERSION_MINIMUM=3.5` for every cargo build
  (also set in both workflows). This is what failed the first
  `v1.0.0-rc1` release run at its Clippy step.
- Two `needless_return` clippy errors in the Windows gamepad factory
  (`crates/input`), which `-D warnings` turned into failures.
- Client session classification: a `Busy` rejection was always reported
  as "the host is still ending the previous session" and treated as a
  transient loss. That wording (and the auto-reconnect retry) now only
  applies to reconnect attempts, where the ending session is our own;
  a first attempt rejected as busy is a plain rejection carrying the
  host's reason ("the host is already in a session"). Found by the
  `pairing_disabled_and_busy` loopback test on the Windows runner.
- cargo-deny: allow the `Unlicense` license (ksni, a Linux system-tray
  dependency of Slint) and declare explicit versions for the internal
  workspace crates, which recent cargo-deny treats as wildcard
  dependencies when the path is given without a version.
- Dependency lockfile refresh: clears every RustSec vulnerability and
  yanked-version error cargo-deny reported (serde_json, url, zbus,
  serde, among others). The remaining "unmaintained" notices — all
  transitive Slint-stack crates plus `audiopus_sys`, for which no
  maintained alternative exists — are ignored explicitly in
  `deny.toml`, each with its RUSTSEC id and a justification;
  vulnerabilities and yanked versions remain denied.

## [1.0.0-rc1] - 2027-01-01

First release candidate of the 1.0 line. Everything below is implemented
and covered by unit tests on the portable code; see **Known limitations**
for what has *not* been validated yet — this pre-release exists to run
those validations.

### Added

- **Remote cursor overlay**: the host cursor's shape (reliable control
  message) and position (dedicated datagrams) are drawn over the stream
  on the client, and the local cursor is hidden over the video area.
- **Host-side resolution scaling**: the host honours the client's
  `max_width`/`max_height` cap with a bilinear BGRA scaler before
  encoding (ratio preserved, never upscales, even dimensions).
- **Adaptive bitrate**: the negotiated bitrate is now a ceiling; a
  tested policy controller lowers/raises the encoder target from the
  client's per-second reports (frame drops, RTT, decode time), with
  hysteresis and a floor.
- **End-to-end audio**: host system audio (WASAPI loopback) encoded in
  Opus, carried in the existing authenticated QUIC connection
  (datagrams, bounded jitter buffer, loss concealment on the client).
  Negotiated per session, with a desktop setting.
- **Gamepads**: local pads (gilrs) are forwarded as complete snapshots
  over the control stream and applied to virtual Xbox 360 pads on the
  host via ViGEmBus. ViGEmBus is never installed by RustStream: without
  it, the feature degrades cleanly and the session continues.
- **Relative mouse / pointer lock**: clicking the video locks the
  pointer; movement is sent as relative deltas (`MouseMoveRel`, which
  the host already applied) with the remote cursor as the visible
  pointer.
- **Internet connectivity (phase 5)**: rendezvous relay
  (`ruststream-relay`, self-hostable, one command) with 6-character
  session codes, NAT hole punching with a relayed fallback, and
  automatic client reconnection (exponential backoff, 5-minute budget,
  session resume for already-paired devices, input purge between
  attempts, relay slot reclaim by the same device). Pairing (SAS code)
  remains mandatory; the session code is not an authentication secret.
- **Estimated display latency**: video frames carry the host monotonic
  capture instant; an NTP-style clock sync on the control stream
  estimates the offset between the two monotonic clocks, yielding an
  *estimated* capture → presentation latency (p50/p95 over the last
  300 frames), shown in the CLI and desktop stats and reported to the
  host. It is an estimate, not a measurement.
- **Session export**: a structured JSON report of a finished session
  (versions, negotiated parameters, direct/relayed path, final stats,
  estimated latency, audio counters, reconnection events) — CLI
  `--export-session <file>`, and one file per session in the desktop
  app's `sessions` folder.
- **Windows installer**: per-user Inno Setup installer (no admin
  rights) with desktop app, CLI and relay, plus a tag-triggered
  release workflow that builds a portable zip and the installer and
  creates a draft GitHub release.

### Known limitations

- **Not yet validated between two physical PCs.** The full two-PC
  validation grid (see `docs/validation/`) — video, input, audio,
  gamepads, reconnection, relayed sessions — still has to be run;
  several Windows-only code paths (DXGI cursor capture, WASAPI,
  ViGEm sink, Slint overlay) are compile-checked at best.
- **NVIDIA/AMD Media Foundation encoders/decoders unvalidated.** The
  hardware path is generic (the GPU vendors' MFTs), but only Intel
  Quick Sync on Iris Xe has actually been tested.
- **Rotated (portrait) displays unvalidated.** DXGI rotation is applied
  and unit-tested, but never exercised on a real rotated screen,
  including pointer position on such displays.
- **General-purpose USB redirection is postponed past 1.0.** It
  requires a kernel-mode virtual host controller driver on the host,
  which this project cannot sign or distribute; see
  `docs/validation/AUDIT-USB.md` for the full audit and the recorded
  future route (user-installed usbipd-win/usbip-win2 interop over the
  QUIC connection).
- The relay/rendezvous path has never run on real network sockets yet
  (unit-tested logic only); a public relay deployment is pending the
  two-PC validation.

[1.0.0-rc1]: https://github.com/dorianskyfr/RustStream/releases/tag/v1.0.0-rc1

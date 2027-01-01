//! ViGEmBus backend for [`GamepadSink`](super::GamepadSink): one virtual
//! Xbox 360 wired controller per slot, plugged in on first use.
//!
//! This module only *talks to* the ViGEmBus driver through the
//! `vigem-client` crate. Nothing here installs, downloads or bundles the
//! driver: [`VigemSink::connect`] simply fails with
//! `vigem_client::Error::BusNotFound` when it is absent, and the factory
//! in the parent module degrades to a no-op sink.

use std::sync::Arc;

use ruststream_protocol::gamepad::MAX_GAMEPADS;
use vigem_client::{Client, TargetId, XButtons, XGamepad, Xbox360Wired};

use super::{GamepadSink, GamepadState, slot_index, to_xinput};

type Target = Xbox360Wired<Arc<Client>>;

/// ViGEmBus gamepad sink. Owns the bus connection and up to
/// [`MAX_GAMEPADS`] virtual Xbox 360 pads.
///
/// Not `Debug` through the vigem-client types, so `Debug` is written by
/// hand (slot occupancy only).
pub struct VigemSink {
    client: Arc<Client>,
    targets: [Option<Target>; MAX_GAMEPADS as usize],
    /// Slots whose plug-in already failed once this session: not retried
    /// on every snapshot (a failing bus would otherwise spam the log and
    /// stall on `wait_ready`).
    failed: [bool; MAX_GAMEPADS as usize],
}

impl std::fmt::Debug for VigemSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VigemSink")
            .field(
                "plugged",
                &self.targets.iter().map(|t| t.is_some()).collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl VigemSink {
    /// Connects to the ViGEmBus driver. Fails (without any side effect)
    /// when the driver is not installed.
    pub fn connect() -> Result<Self, vigem_client::Error> {
        Ok(Self {
            client: Arc::new(Client::connect()?),
            targets: std::array::from_fn(|_| None),
            failed: [false; MAX_GAMEPADS as usize],
        })
    }

    /// Plugs the virtual pad for `idx` in and waits until it accepts
    /// updates. On failure the slot is marked failed for the session.
    fn plug(&mut self, idx: usize) -> Option<&mut Target> {
        if self.targets[idx].is_none() && !self.failed[idx] {
            let mut target = Xbox360Wired::new(self.client.clone(), TargetId::XBOX360_WIRED);
            let ready = target
                .plugin()
                .and_then(|()| target.wait_ready())
                .map_err(|e| {
                    tracing::warn!(slot = idx, error = %e, "cannot plug virtual gamepad");
                    self.failed[idx] = true;
                });
            if ready.is_ok() {
                tracing::info!(slot = idx, "virtual Xbox 360 gamepad plugged in (ViGEmBus)");
                self.targets[idx] = Some(target);
            }
        }
        self.targets[idx].as_mut()
    }

    fn unplug(&mut self, idx: usize) {
        if let Some(mut target) = self.targets[idx].take() {
            // Neutral report first, so no button can stay stuck if the
            // unplug itself is what the game observes.
            let _ = target.update(&XGamepad::default());
            if let Err(e) = target.unplug() {
                tracing::debug!(slot = idx, error = %e, "virtual gamepad unplug failed");
            }
        }
    }
}

impl GamepadSink for VigemSink {
    fn apply(&mut self, state: &GamepadState) {
        let Some(idx) = slot_index(state.slot) else {
            return;
        };
        let report = to_xinput(state);
        let gamepad = XGamepad {
            buttons: XButtons {
                raw: report.buttons,
            },
            left_trigger: report.left_trigger,
            right_trigger: report.right_trigger,
            thumb_lx: report.thumb_lx,
            thumb_ly: report.thumb_ly,
            thumb_rx: report.thumb_rx,
            thumb_ry: report.thumb_ry,
        };
        if let Some(target) = self.plug(idx)
            && let Err(e) = target.update(&gamepad)
        {
            tracing::debug!(slot = idx, error = %e, "virtual gamepad update failed");
        }
    }

    fn remove(&mut self, slot: u8) {
        if let Some(idx) = slot_index(slot) {
            self.unplug(idx);
            self.failed[idx] = false;
        }
    }

    fn release_all(&mut self) {
        for idx in 0..MAX_GAMEPADS as usize {
            self.unplug(idx);
            self.failed[idx] = false;
        }
    }
}

impl Drop for VigemSink {
    fn drop(&mut self) {
        self.release_all();
    }
}

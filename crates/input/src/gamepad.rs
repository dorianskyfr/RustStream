//! Host-side gamepad output: a [`GamepadSink`] applies the
//! [`GamepadState`] snapshots received from the client to virtual pads.
//!
//! The real sink is [`vigem::VigemSink`] (Windows only): it plugs virtual
//! Xbox 360 controllers into **ViGEmBus**. RustStream never installs,
//! downloads or bundles that driver — if it is absent, the sink factory
//! logs one clear warning and degrades to a no-op sink, and the session
//! continues without gamepads. Installing a driver is the user's decision
//! (see SECURITY.md), never something the program does silently.
//!
//! Snapshots are complete states, so applying one is idempotent: a pad is
//! created on the first non-neutral snapshot for its slot, updated on
//! every snapshot, and neutralised + unplugged on removal or at the end
//! of the session ([`GamepadSink::release_all`]).

pub use ruststream_protocol::GamepadState;
use ruststream_protocol::gamepad::MAX_GAMEPADS;
use ruststream_protocol::gamepad::{
    BTN_A, BTN_B, BTN_BACK, BTN_DPAD_DOWN, BTN_DPAD_LEFT, BTN_DPAD_RIGHT, BTN_DPAD_UP, BTN_GUIDE,
    BTN_L3, BTN_LB, BTN_R3, BTN_RB, BTN_START, BTN_X, BTN_Y,
};

#[cfg(windows)]
pub mod vigem;

/// Where the host sends received gamepad snapshots.
pub trait GamepadSink: Send {
    /// Applies a complete snapshot, plugging the virtual pad for
    /// `state.slot` in first if needed.
    fn apply(&mut self, state: &GamepadState);
    /// The pad in `slot` went away: neutral state, then unplug.
    fn remove(&mut self, slot: u8);
    /// End of session: neutralise and unplug every pad.
    fn release_all(&mut self);
}

/// Sink that discards everything (view-only sessions, tests, platforms
/// without a virtual-pad backend).
#[derive(Debug, Default)]
pub struct NullGamepadSink;

impl GamepadSink for NullGamepadSink {
    fn apply(&mut self, _state: &GamepadState) {}
    fn remove(&mut self, _slot: u8) {}
    fn release_all(&mut self) {}
}

/// Sink used when ViGEmBus is not installed: the factory has already
/// logged why gamepads are ignored, so this sink stays silent and simply
/// discards states. The session is never affected.
#[derive(Debug, Default)]
pub struct UnavailableGamepadSink;

impl GamepadSink for UnavailableGamepadSink {
    fn apply(&mut self, _state: &GamepadState) {}
    fn remove(&mut self, _slot: u8) {}
    fn release_all(&mut self) {}
}

/// Builds the gamepad sink for a hosting session.
///
/// On Windows this connects to ViGEmBus **only if the driver is already
/// installed**; any failure (driver absent, version mismatch, bus busy)
/// is logged once as a warning and degrades to
/// [`UnavailableGamepadSink`]. On other platforms there is no virtual-pad
/// backend and the sink is a plain no-op.
pub fn host_gamepad_sink() -> Box<dyn GamepadSink> {
    #[cfg(windows)]
    {
        match vigem::VigemSink::connect() {
            Ok(sink) => {
                tracing::info!("ViGEmBus connected: remote gamepads enabled");
                return Box::new(sink);
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "ViGEmBus unavailable: remote gamepads will be ignored \
                     (install the ViGEmBus driver to enable them; RustStream never installs drivers itself)"
                );
                return Box::new(UnavailableGamepadSink);
            }
        }
    }
    #[cfg(not(windows))]
    {
        Box::new(NullGamepadSink)
    }
}

/// A gamepad report in the XInput layout ViGEm expects. Kept separate
/// from the vigem-client types so the translation is testable on every
/// platform.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XInputReport {
    /// XInput button flags (`XINPUT_GAMEPAD_*` values).
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub thumb_lx: i16,
    pub thumb_ly: i16,
    pub thumb_rx: i16,
    pub thumb_ry: i16,
}

// XInput button flags (winapi `XINPUT_GAMEPAD_*`), the layout ViGEm's
// XGamepad uses. RustStream's wire bitmap (ruststream-protocol) has its
// own bit order; `to_xinput` is the single translation point.
const XI_DPAD_UP: u16 = 0x0001;
const XI_DPAD_DOWN: u16 = 0x0002;
const XI_DPAD_LEFT: u16 = 0x0004;
const XI_DPAD_RIGHT: u16 = 0x0008;
const XI_START: u16 = 0x0010;
const XI_BACK: u16 = 0x0020;
const XI_LTHUMB: u16 = 0x0040;
const XI_RTHUMB: u16 = 0x0080;
const XI_LB: u16 = 0x0100;
const XI_RB: u16 = 0x0200;
const XI_GUIDE: u16 = 0x0400;
const XI_A: u16 = 0x1000;
const XI_B: u16 = 0x2000;
const XI_X: u16 = 0x4000;
const XI_Y: u16 = 0x8000;

/// Translates a wire snapshot into the XInput layout. The digital
/// trigger bits (`BTN_LT`/`BTN_RT`) have no XInput button equivalent —
/// XInput triggers are purely analog — so they are dropped here; the
/// analog fields carry the information.
pub fn to_xinput(state: &GamepadState) -> XInputReport {
    let b = state.buttons;
    let mut out = 0u16;
    if b & BTN_A != 0 {
        out |= XI_A;
    }
    if b & BTN_B != 0 {
        out |= XI_B;
    }
    if b & BTN_X != 0 {
        out |= XI_X;
    }
    if b & BTN_Y != 0 {
        out |= XI_Y;
    }
    if b & BTN_LB != 0 {
        out |= XI_LB;
    }
    if b & BTN_RB != 0 {
        out |= XI_RB;
    }
    if b & BTN_BACK != 0 {
        out |= XI_BACK;
    }
    if b & BTN_START != 0 {
        out |= XI_START;
    }
    if b & BTN_L3 != 0 {
        out |= XI_LTHUMB;
    }
    if b & BTN_R3 != 0 {
        out |= XI_RTHUMB;
    }
    if b & BTN_DPAD_UP != 0 {
        out |= XI_DPAD_UP;
    }
    if b & BTN_DPAD_DOWN != 0 {
        out |= XI_DPAD_DOWN;
    }
    if b & BTN_DPAD_LEFT != 0 {
        out |= XI_DPAD_LEFT;
    }
    if b & BTN_DPAD_RIGHT != 0 {
        out |= XI_DPAD_RIGHT;
    }
    if b & BTN_GUIDE != 0 {
        out |= XI_GUIDE;
    }
    XInputReport {
        buttons: out,
        left_trigger: state.left_trigger,
        right_trigger: state.right_trigger,
        thumb_lx: state.axes[0],
        thumb_ly: state.axes[1],
        thumb_rx: state.axes[2],
        thumb_ry: state.axes[3],
    }
}

/// Slot index for arrays sized by [`MAX_GAMEPADS`]; wire states are
/// validated before they reach a sink, but a sink must never panic on a
/// bad slot, so out-of-range slots map to `None` and are ignored.
/// (Used by the Windows ViGEm sink; unused on other platforms.)
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn slot_index(slot: u8) -> Option<usize> {
    if slot < MAX_GAMEPADS {
        Some(usize::from(slot))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruststream_protocol::gamepad::{BTN_LT, BTN_RT, BUTTON_MASK};

    #[test]
    fn xinput_translation_matches_xinput_layout() {
        // The vigem-client doc example: XButtons!(UP|RIGHT|LB|A|X) = 0x5109.
        let s = GamepadState {
            slot: 0,
            buttons: BTN_DPAD_UP | BTN_DPAD_RIGHT | BTN_LB | BTN_A | BTN_X,
            left_trigger: 12,
            right_trigger: 34,
            axes: [1, -2, 3, -4],
        };
        let r = to_xinput(&s);
        assert_eq!(r.buttons, 0x5109);
        assert_eq!(r.left_trigger, 12);
        assert_eq!(r.right_trigger, 34);
        assert_eq!(
            (r.thumb_lx, r.thumb_ly, r.thumb_rx, r.thumb_ry),
            (1, -2, 3, -4)
        );
    }

    #[test]
    fn xinput_translation_full_bitmap() {
        let s = GamepadState {
            slot: 0,
            buttons: BUTTON_MASK,
            ..GamepadState::default()
        };
        let r = to_xinput(&s);
        // Every XInput bit except the two unused ones (0x0800) and the
        // digital triggers, which have no XInput button.
        assert_eq!(r.buttons, 0xF7FF);
        // Digital trigger bits alone produce no XInput button.
        let s = GamepadState {
            slot: 0,
            buttons: BTN_LT | BTN_RT,
            ..GamepadState::default()
        };
        assert_eq!(to_xinput(&s).buttons, 0);
    }

    #[test]
    fn noop_sinks_accept_everything() {
        let state = GamepadState {
            slot: 3,
            buttons: BUTTON_MASK,
            left_trigger: 255,
            right_trigger: 255,
            axes: [i16::MAX; 4],
        };
        for sink in [
            Box::new(NullGamepadSink) as Box<dyn GamepadSink>,
            Box::new(UnavailableGamepadSink),
        ] {
            let mut sink = sink;
            sink.apply(&state);
            // Out-of-range slots must not panic a sink either.
            sink.apply(&GamepadState { slot: 250, ..state });
            sink.remove(0);
            sink.remove(250);
            sink.release_all();
        }
    }

    #[test]
    fn factory_sink_is_usable() {
        // On this (non-Windows) test platform the factory yields the null
        // sink; on Windows without ViGEmBus it yields the unavailable
        // sink. Either way it must accept states without panicking.
        let mut sink = host_gamepad_sink();
        sink.apply(&GamepadState::neutral(0));
        sink.release_all();
    }
}

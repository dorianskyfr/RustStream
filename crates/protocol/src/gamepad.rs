//! Gamepad state forwarded from the client to the host.
//!
//! A [`GamepadState`] is a complete snapshot of one pad (not a delta): the
//! client sends one whenever the state changes, plus a periodic heartbeat,
//! so a lost or reordered update can never leave a button stuck — the next
//! snapshot replaces the whole state. On the host the snapshot is applied
//! to a virtual Xbox 360 pad (ViGEmBus); see `ruststream-input`.
//!
//! The layout follows the Xbox controller: axes are `[LX, LY, RX, RY]`
//! with the XInput sign convention (X positive to the right, **Y positive
//! up**), triggers are analog `0..=255`, and the digital buttons are the
//! bitmap below. The bitmap order is RustStream's own (it is *not* the
//! XInput wire order); the host translates it when feeding ViGEm.

use serde::{Deserialize, Serialize};

use crate::ProtocolError;

/// Highest number of gamepads forwarded simultaneously (slots `0..4`).
pub const MAX_GAMEPADS: u8 = 4;

/// Button bitmap of [`GamepadState::buttons`]: A (the bottom face button).
pub const BTN_A: u32 = 1 << 0;
/// Button bitmap: B (right face button).
pub const BTN_B: u32 = 1 << 1;
/// Button bitmap: X (left face button).
pub const BTN_X: u32 = 1 << 2;
/// Button bitmap: Y (top face button).
pub const BTN_Y: u32 = 1 << 3;
/// Button bitmap: left bumper (LB).
pub const BTN_LB: u32 = 1 << 4;
/// Button bitmap: right bumper (RB).
pub const BTN_RB: u32 = 1 << 5;
/// Button bitmap: left trigger pressed digitally (analog value in
/// [`GamepadState::left_trigger`]).
pub const BTN_LT: u32 = 1 << 6;
/// Button bitmap: right trigger pressed digitally (analog value in
/// [`GamepadState::right_trigger`]).
pub const BTN_RT: u32 = 1 << 7;
/// Button bitmap: Back / View button.
pub const BTN_BACK: u32 = 1 << 8;
/// Button bitmap: Start / Menu button.
pub const BTN_START: u32 = 1 << 9;
/// Button bitmap: left stick click (L3).
pub const BTN_L3: u32 = 1 << 10;
/// Button bitmap: right stick click (R3).
pub const BTN_R3: u32 = 1 << 11;
/// Button bitmap: D-pad up.
pub const BTN_DPAD_UP: u32 = 1 << 12;
/// Button bitmap: D-pad down.
pub const BTN_DPAD_DOWN: u32 = 1 << 13;
/// Button bitmap: D-pad left.
pub const BTN_DPAD_LEFT: u32 = 1 << 14;
/// Button bitmap: D-pad right.
pub const BTN_DPAD_RIGHT: u32 = 1 << 15;
/// Button bitmap: Guide / Xbox button. Many pads never report it (the OS
/// may keep it for itself); it is forwarded when the client sees it.
pub const BTN_GUIDE: u32 = 1 << 16;

/// Every defined button bit; anything outside this mask is malformed.
pub const BUTTON_MASK: u32 = (1 << 17) - 1;

/// Index of the left stick X axis in [`GamepadState::axes`].
pub const AXIS_LX: usize = 0;
/// Index of the left stick Y axis in [`GamepadState::axes`] (up positive).
pub const AXIS_LY: usize = 1;
/// Index of the right stick X axis in [`GamepadState::axes`].
pub const AXIS_RX: usize = 2;
/// Index of the right stick Y axis in [`GamepadState::axes`] (up positive).
pub const AXIS_RY: usize = 3;

/// A complete snapshot of one gamepad, identified by its `slot`
/// (`0..MAX_GAMEPADS`). Serialised as the payload of
/// `ControlMessage::GamepadState` — the postcard layout is exactly the
/// fields in declaration order, as if the variant carried them inline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamepadState {
    pub slot: u8,
    /// Digital buttons, see the `BTN_*` constants.
    pub buttons: u32,
    /// Analog left trigger, `0..=255`.
    pub left_trigger: u8,
    /// Analog right trigger, `0..=255`.
    pub right_trigger: u8,
    /// Stick axes `[LX, LY, RX, RY]`, XInput convention (Y up positive),
    /// symmetrical range `-32767..=32767`.
    pub axes: [i16; 4],
}

impl GamepadState {
    /// The all-released state for `slot` (what the host applies when a pad
    /// goes away, before unplugging the virtual pad).
    pub fn neutral(slot: u8) -> Self {
        Self {
            slot,
            ..Self::default()
        }
    }

    /// Whether nothing is pressed and every axis/trigger is centred.
    pub fn is_neutral(&self) -> bool {
        self.buttons == 0
            && self.left_trigger == 0
            && self.right_trigger == 0
            && self.axes == [0; 4]
    }

    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.slot >= MAX_GAMEPADS {
            return Err(ProtocolError::Malformed("gamepad slot out of range"));
        }
        if self.buttons & !BUTTON_MASK != 0 {
            return Err(ProtocolError::Malformed("unknown gamepad button bits"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ControlMessage;

    fn sample() -> GamepadState {
        GamepadState {
            slot: 2,
            buttons: BTN_A | BTN_LB | BTN_DPAD_UP | BTN_GUIDE,
            left_trigger: 200,
            right_trigger: 0,
            axes: [12_345, -12_345, 0, 32_767],
        }
    }

    #[test]
    fn roundtrip_control_messages() {
        for msg in [
            ControlMessage::GamepadState(sample()),
            ControlMessage::GamepadRemoved { slot: 3 },
        ] {
            assert!(msg.validate().is_ok(), "{msg:?}");
            let bytes = postcard::to_allocvec(&msg).expect("encode");
            let back: ControlMessage = postcard::from_bytes(&bytes).expect("decode");
            assert_eq!(msg, back);
        }
    }

    #[test]
    fn validation_rejects_bad_slot_and_bits() {
        let mut s = sample();
        s.slot = MAX_GAMEPADS;
        assert!(s.validate().is_err());
        assert!(ControlMessage::GamepadState(s).validate().is_err());
        assert!(
            ControlMessage::GamepadRemoved { slot: 9 }
                .validate()
                .is_err()
        );

        let mut s = sample();
        s.buttons |= 1 << 31;
        assert!(s.validate().is_err());
        // Every defined bit together is fine.
        s.buttons = BUTTON_MASK;
        assert!(s.validate().is_ok());
    }

    #[test]
    fn neutral_is_neutral() {
        let s = GamepadState::neutral(1);
        assert!(s.is_neutral());
        assert_eq!(s.slot, 1);
        assert!(s.validate().is_ok());
        assert!(!sample().is_neutral());
    }
}

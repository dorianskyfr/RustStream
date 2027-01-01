//! Client-side gamepad forwarding.
//!
//! A dedicated thread (`rs-client-gamepad`) polls local pads through
//! `gilrs`, maps each one to a wire [`GamepadState`] snapshot and queues
//! it through the session's existing input channel
//! ([`InputSender`]); the session routes snapshots to the control stream
//! (see `client.rs`). Nothing here talks to the network directly.
//!
//! The mapping and the send policy are pure and unit-tested:
//!
//! * [`PadSnapshot`] is the raw, gilrs-shaped state of one pad;
//!   [`map_snapshot`] converts it (axial dead zone, trigger scaling,
//!   button bitmap).
//! * [`SlotTracker`] decides *when* a snapshot is sent: on change, at
//!   most every [`MIN_SEND_INTERVAL`] (125 Hz), plus a heartbeat every
//!   [`HEARTBEAT`] so the host's view can never silently go stale, and a
//!   single `Removed` when the pad disappears.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ruststream_protocol::InputEvent;
use ruststream_protocol::gamepad::{
    BTN_A, BTN_B, BTN_BACK, BTN_DPAD_DOWN, BTN_DPAD_LEFT, BTN_DPAD_RIGHT, BTN_DPAD_UP, BTN_GUIDE,
    BTN_L3, BTN_LB, BTN_LT, BTN_R3, BTN_RB, BTN_RT, BTN_START, BTN_X, BTN_Y, GamepadState,
    MAX_GAMEPADS,
};

use crate::client::InputSender;

/// Axial dead zone applied to every stick axis: deflections below this
/// are reported as centred. 0.12 is the usual compromise between drift
/// on worn sticks and responsiveness; the remaining travel is rescaled
/// to the full range so full deflection still reaches ±32767.
pub const DEADZONE: f32 = 0.12;

/// Analog trigger value above which the digital `BTN_LT`/`BTN_RT` bit is
/// also set (the analog byte always carries the exact value).
pub const TRIGGER_DIGITAL_THRESHOLD: f32 = 0.5;

/// Minimum interval between two snapshots of the same pad (~125 Hz).
pub const MIN_SEND_INTERVAL: Duration = Duration::from_millis(8);

/// How long an unchanged state may go unsent before a heartbeat
/// snapshot repeats it.
pub const HEARTBEAT: Duration = Duration::from_secs(1);

/// Poll period of the forwarding thread.
const POLL_INTERVAL: Duration = Duration::from_millis(4);

/// Raw state of one physical pad, as read from gilrs: buttons as
/// booleans, triggers as `0.0..=1.0`, stick axes as `-1.0..=1.0` with
/// the gilrs convention (X right, **Y up** — gilrs normalises the
/// platform axes to exactly the XInput convention the wire uses).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PadSnapshot {
    pub a: bool,
    pub b: bool,
    pub x: bool,
    pub y: bool,
    pub lb: bool,
    pub rb: bool,
    pub back: bool,
    pub start: bool,
    pub guide: bool,
    pub l3: bool,
    pub r3: bool,
    pub dpad_up: bool,
    pub dpad_down: bool,
    pub dpad_left: bool,
    pub dpad_right: bool,
    /// Analog left trigger, `0.0..=1.0`.
    pub left_trigger: f32,
    /// Analog right trigger, `0.0..=1.0`.
    pub right_trigger: f32,
    pub lx: f32,
    pub ly: f32,
    pub rx: f32,
    pub ry: f32,
}

/// Applies the axial dead zone and rescales to the wire's symmetrical
/// `i16` range. Non-finite inputs (a misbehaving driver) map to centre.
fn apply_deadzone(v: f32) -> i16 {
    if !v.is_finite() {
        return 0;
    }
    let a = v.abs();
    if a <= DEADZONE {
        return 0;
    }
    let scaled = ((a - DEADZONE) / (1.0 - DEADZONE)).min(1.0);
    (v.signum() * scaled * f32::from(i16::MAX)).round() as i16
}

/// Scales an analog trigger `0.0..=1.0` to a byte. Non-finite or
/// negative inputs clamp to 0.
fn trigger_byte(v: f32) -> u8 {
    if !v.is_finite() {
        return 0;
    }
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Converts a raw pad snapshot into the wire state for `slot`.
pub fn map_snapshot(slot: u8, snap: &PadSnapshot) -> GamepadState {
    let mut buttons = 0u32;
    if snap.a {
        buttons |= BTN_A;
    }
    if snap.b {
        buttons |= BTN_B;
    }
    if snap.x {
        buttons |= BTN_X;
    }
    if snap.y {
        buttons |= BTN_Y;
    }
    if snap.lb {
        buttons |= BTN_LB;
    }
    if snap.rb {
        buttons |= BTN_RB;
    }
    if snap.back {
        buttons |= BTN_BACK;
    }
    if snap.start {
        buttons |= BTN_START;
    }
    if snap.guide {
        buttons |= BTN_GUIDE;
    }
    if snap.l3 {
        buttons |= BTN_L3;
    }
    if snap.r3 {
        buttons |= BTN_R3;
    }
    if snap.dpad_up {
        buttons |= BTN_DPAD_UP;
    }
    if snap.dpad_down {
        buttons |= BTN_DPAD_DOWN;
    }
    if snap.dpad_left {
        buttons |= BTN_DPAD_LEFT;
    }
    if snap.dpad_right {
        buttons |= BTN_DPAD_RIGHT;
    }
    if snap.left_trigger > TRIGGER_DIGITAL_THRESHOLD {
        buttons |= BTN_LT;
    }
    if snap.right_trigger > TRIGGER_DIGITAL_THRESHOLD {
        buttons |= BTN_RT;
    }
    GamepadState {
        slot,
        buttons,
        left_trigger: trigger_byte(snap.left_trigger),
        right_trigger: trigger_byte(snap.right_trigger),
        axes: [
            apply_deadzone(snap.lx),
            apply_deadzone(snap.ly),
            apply_deadzone(snap.rx),
            apply_deadzone(snap.ry),
        ],
    }
}

/// What a tracker decided to emit for its slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadUpdate {
    State(GamepadState),
    Removed(u8),
}

/// Send policy for one slot: change detection, rate limiting and
/// heartbeat, plus connect/disconnect edges.
#[derive(Debug)]
pub struct SlotTracker {
    slot: u8,
    present: bool,
    last_sent: Option<GamepadState>,
    last_send_at: Option<Instant>,
}

impl SlotTracker {
    pub fn new(slot: u8) -> Self {
        Self {
            slot,
            present: false,
            last_sent: None,
            last_send_at: None,
        }
    }

    pub fn is_present(&self) -> bool {
        self.present
    }

    /// Feeds the pad's current state (`None` = disconnected) and returns
    /// what to send, if anything. Times are caller-provided so the
    /// policy is deterministic under test.
    pub fn update(&mut self, now: Instant, state: Option<GamepadState>) -> Option<PadUpdate> {
        let Some(state) = state else {
            if self.present {
                self.present = false;
                self.last_sent = None;
                self.last_send_at = None;
                return Some(PadUpdate::Removed(self.slot));
            }
            return None;
        };
        debug_assert_eq!(state.slot, self.slot);
        if !self.present {
            // (Re)connection edge: always send immediately, whatever the
            // state — even neutral, so the host knows the pad exists.
            self.present = true;
            self.last_sent = Some(state);
            self.last_send_at = Some(now);
            return Some(PadUpdate::State(state));
        }
        let elapsed = self
            .last_send_at
            .map_or(Duration::MAX, |t| now.duration_since(t));
        let changed = self.last_sent != Some(state);
        let due = if changed {
            elapsed >= MIN_SEND_INTERVAL
        } else {
            elapsed >= HEARTBEAT
        };
        if due {
            self.last_sent = Some(state);
            self.last_send_at = Some(now);
            Some(PadUpdate::State(state))
        } else {
            None
        }
    }
}

/// Reads the raw snapshot of a gilrs gamepad. Kept separate from
/// [`map_snapshot`] so the conversion stays testable without hardware.
fn snapshot_of(pad: &gilrs::Gamepad<'_>) -> PadSnapshot {
    use gilrs::{Axis, Button};
    let axis = |a: Axis| pad.axis_data(a).map_or(0.0, |d| d.value());
    let trigger = |b: Button| pad.button_data(b).map_or(0.0, |d| d.value());
    PadSnapshot {
        a: pad.is_pressed(Button::South),
        b: pad.is_pressed(Button::East),
        x: pad.is_pressed(Button::West),
        y: pad.is_pressed(Button::North),
        lb: pad.is_pressed(Button::LeftTrigger),
        rb: pad.is_pressed(Button::RightTrigger),
        back: pad.is_pressed(Button::Select),
        start: pad.is_pressed(Button::Start),
        guide: pad.is_pressed(Button::Mode),
        l3: pad.is_pressed(Button::LeftThumb),
        r3: pad.is_pressed(Button::RightThumb),
        dpad_up: pad.is_pressed(Button::DPadUp),
        dpad_down: pad.is_pressed(Button::DPadDown),
        dpad_left: pad.is_pressed(Button::DPadLeft),
        dpad_right: pad.is_pressed(Button::DPadRight),
        left_trigger: trigger(Button::LeftTrigger2),
        right_trigger: trigger(Button::RightTrigger2),
        lx: axis(Axis::LeftStickX),
        ly: axis(Axis::LeftStickY),
        rx: axis(Axis::RightStickX),
        ry: axis(Axis::RightStickY),
    }
}

/// Spawns the `rs-client-gamepad` thread. A failure to initialise gilrs
/// or to spawn is logged once and yields `None`: gamepads are optional,
/// the session must never depend on them.
pub fn spawn_gamepad_thread(
    sender: InputSender,
    stop: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    match std::thread::Builder::new()
        .name("rs-client-gamepad".into())
        .spawn(move || gamepad_loop(sender, stop))
    {
        Ok(h) => Some(h),
        Err(e) => {
            tracing::warn!(error = %e, "cannot spawn gamepad thread; session continues without gamepads");
            None
        }
    }
}

fn gamepad_loop(sender: InputSender, stop: Arc<AtomicBool>) {
    let mut gilrs = match gilrs::Gilrs::new() {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!(error = %e, "gamepad support unavailable; session continues without gamepads");
            return;
        }
    };
    let mut trackers: [SlotTracker; MAX_GAMEPADS as usize] =
        std::array::from_fn(|i| SlotTracker::new(u8::try_from(i).unwrap_or(0)));
    let mut slots: HashMap<gilrs::GamepadId, u8> = HashMap::new();
    while !stop.load(Ordering::Acquire) {
        // gilrs refreshes its internal state from events; drain them.
        while gilrs.next_event().is_some() {}
        let now = Instant::now();
        // Snapshot every connected pad first (ends the gilrs borrow),
        // assigning the lowest free slot to newcomers.
        let mut states: [Option<GamepadState>; MAX_GAMEPADS as usize] = [None; _];
        let mut connected: Vec<gilrs::GamepadId> = Vec::new();
        for (id, pad) in gilrs.gamepads() {
            if !pad.is_connected() {
                continue;
            }
            connected.push(id);
            let slot = match slots.get(&id) {
                Some(&s) => s,
                None => {
                    let s = (0..MAX_GAMEPADS)
                        .find(|s| !slots.values().any(|v| v == s))
                        .unwrap_or(MAX_GAMEPADS);
                    slots.insert(id, s);
                    s
                }
            };
            if slot < MAX_GAMEPADS {
                let snap = snapshot_of(&pad);
                states[usize::from(slot)] = Some(map_snapshot(slot, &snap));
            }
        }
        slots.retain(|id, _| connected.contains(id));
        for (tracker, state) in trackers.iter_mut().zip(states) {
            match tracker.update(now, state) {
                Some(PadUpdate::State(s)) => sender.send(InputEvent::GamepadState(s)),
                Some(PadUpdate::Removed(slot)) => {
                    sender.send(InputEvent::GamepadRemoved { slot });
                }
                None => {}
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    // Leaving: unplug promptly rather than waiting for the host's
    // session teardown.
    for (slot, tracker) in trackers.iter().enumerate() {
        if tracker.is_present() {
            sender.send(InputEvent::GamepadRemoved {
                slot: u8::try_from(slot).unwrap_or(0),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: Duration = Duration::from_secs(1_000);

    fn at(d: Duration) -> Instant {
        Instant::now() + d
    }

    fn state(slot: u8, buttons: u32) -> GamepadState {
        GamepadState {
            slot,
            buttons,
            ..GamepadState::default()
        }
    }

    #[test]
    fn deadzone_is_axial_and_rescaled() {
        assert_eq!(apply_deadzone(0.0), 0);
        assert_eq!(apply_deadzone(DEADZONE), 0);
        assert_eq!(apply_deadzone(-DEADZONE / 2.0), 0);
        assert_eq!(apply_deadzone(1.0), i16::MAX);
        assert_eq!(apply_deadzone(-1.0), -i16::MAX);
        // Beyond full deflection clamps.
        assert_eq!(apply_deadzone(1.5), i16::MAX);
        // Halfway between the dead zone edge and full deflection maps to
        // about half range.
        let mid = apply_deadzone(DEADZONE + (1.0 - DEADZONE) / 2.0);
        assert!(
            (i16::MAX / 2 - 2..=i16::MAX / 2 + 2).contains(&mid),
            "{mid}"
        );
        assert_eq!(apply_deadzone(f32::NAN), 0);
        assert_eq!(apply_deadzone(f32::INFINITY), 0);
    }

    #[test]
    fn mapping_sets_bitmap_triggers_and_axes() {
        let snap = PadSnapshot {
            a: true,
            y: true,
            lb: true,
            dpad_left: true,
            guide: true,
            left_trigger: 0.75,
            right_trigger: 0.25,
            lx: 1.0,
            ly: -1.0,
            rx: 0.05, // inside the dead zone
            ry: 0.0,
            ..PadSnapshot::default()
        };
        let s = map_snapshot(1, &snap);
        assert_eq!(s.slot, 1);
        assert_eq!(
            s.buttons,
            BTN_A | BTN_Y | BTN_LB | BTN_DPAD_LEFT | BTN_GUIDE | BTN_LT
        );
        assert_eq!(s.left_trigger, 191); // 0.75 * 255
        assert_eq!(s.right_trigger, 64); // 0.25 * 255
        assert_eq!(s.axes, [i16::MAX, -i16::MAX, 0, 0]);
        assert!(s.validate().is_ok());
    }

    #[test]
    fn trigger_digital_bit_threshold() {
        let mut snap = PadSnapshot {
            left_trigger: TRIGGER_DIGITAL_THRESHOLD,
            ..PadSnapshot::default()
        };
        assert_eq!(map_snapshot(0, &snap).buttons & BTN_LT, 0);
        snap.left_trigger = TRIGGER_DIGITAL_THRESHOLD + 0.01;
        assert_ne!(map_snapshot(0, &snap).buttons & BTN_LT, 0);
        assert_eq!(trigger_byte(-0.5), 0);
        assert_eq!(trigger_byte(2.0), 255);
        assert_eq!(trigger_byte(f32::NAN), 0);
    }

    #[test]
    fn tracker_sends_on_connect_change_and_removal() {
        let mut t = SlotTracker::new(0);
        let t0 = at(T0);
        // Nothing connected: silence.
        assert_eq!(t.update(t0, None), None);
        // Connection edge sends immediately, even a neutral state.
        assert_eq!(
            t.update(t0, Some(state(0, 0))),
            Some(PadUpdate::State(state(0, 0)))
        );
        // A change inside the rate-limit window is held…
        let t1 = t0 + MIN_SEND_INTERVAL / 2;
        assert_eq!(t.update(t1, Some(state(0, BTN_A))), None);
        // …and delivered once the window has elapsed.
        let t2 = t0 + MIN_SEND_INTERVAL;
        assert_eq!(
            t.update(t2, Some(state(0, BTN_A))),
            Some(PadUpdate::State(state(0, BTN_A)))
        );
        // Unchanged: nothing before the heartbeat, heartbeat at 1 s.
        assert_eq!(t.update(t2 + HEARTBEAT / 2, Some(state(0, BTN_A))), None);
        assert_eq!(
            t.update(t2 + HEARTBEAT, Some(state(0, BTN_A))),
            Some(PadUpdate::State(state(0, BTN_A)))
        );
        // Disconnection reports Removed exactly once.
        assert_eq!(t.update(t2 + HEARTBEAT, None), Some(PadUpdate::Removed(0)));
        assert_eq!(t.update(t2 + HEARTBEAT, None), None);
        // Reconnection sends immediately again.
        assert_eq!(
            t.update(t2 + HEARTBEAT, Some(state(0, BTN_B))),
            Some(PadUpdate::State(state(0, BTN_B)))
        );
    }

    #[test]
    fn tracker_change_back_within_window_is_not_sent() {
        let mut t = SlotTracker::new(2);
        let t0 = at(T0);
        assert!(t.update(t0, Some(state(2, 0))).is_some());
        // Press and release inside one rate-limit window: the host never
        // sees the press, and its state stays correct (neutral).
        assert_eq!(
            t.update(t0 + MIN_SEND_INTERVAL / 2, Some(state(2, BTN_A))),
            None
        );
        assert_eq!(t.update(t0 + MIN_SEND_INTERVAL, Some(state(2, 0))), None);
    }
}

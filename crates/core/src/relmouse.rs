//! Relative-mouse mode (pointer lock) state machine.
//!
//! In relative mode the client hides its local pointer, confines it to
//! the streamed image and keeps warping it back to the centre; the host
//! receives `InputEvent::MouseMoveRel` deltas instead of absolute
//! positions — what first-person games expect. This module is the pure,
//! platform-free part: given the pointer positions the UI reports (in
//! image coordinates, any unit), it computes the deltas to send.
//!
//! Contract with the caller:
//!
//! * feed every pointer position with [`RelativeMouse::on_move`];
//! * when it returns `Some(delta)`, send the delta **and warp the OS
//!   pointer to the centre of the view**. The warp's own event then lands
//!   exactly on the centre and produces no delta, so motion is never
//!   double-counted;
//! * when it returns `None`, do not warp.
//!
//! Engagement is the UI's business (a click in the video locks, the
//! escape chord unlocks); this machine only tracks `locked` plus the
//! last seen position.

/// Pointer-lock state and delta computation.
#[derive(Debug, Default, Clone)]
pub struct RelativeMouse {
    locked: bool,
    /// Last position fed to `on_move`, or the centre after a delta was
    /// emitted (the caller warps the pointer there).
    last: Option<(f32, f32)>,
}

impl RelativeMouse {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// Enters relative mode. The next position only establishes the
    /// baseline — locking never emits a spurious delta, wherever the
    /// pointer happens to be.
    pub fn lock(&mut self) {
        self.locked = true;
        self.last = None;
    }

    /// Leaves relative mode; subsequent positions are ignored.
    pub fn unlock(&mut self) {
        self.locked = false;
        self.last = None;
    }

    /// Feeds a pointer position `(x, y)` inside a `w`×`h` view. Returns
    /// the delta to forward (and signals, by being `Some`, that the
    /// caller must warp the pointer back to the view centre), or `None`
    /// when there is nothing to send.
    pub fn on_move(&mut self, x: f32, y: f32, w: f32, h: f32) -> Option<(i32, i32)> {
        if !self.locked || w <= 1.0 || h <= 1.0 || !x.is_finite() || !y.is_finite() {
            return None;
        }
        let centre = (w / 2.0, h / 2.0);
        let Some((lx, ly)) = self.last else {
            // First position after locking: baseline only.
            self.last = Some((x, y));
            return None;
        };
        let (dx, dy) = (x - lx, y - ly);
        if dx.abs() < 0.5 && dy.abs() < 0.5 {
            // Sub-pixel jitter, or the echo of our own warp landing on
            // the centre: not motion. Track the position so slow drift
            // is measured from the latest point, not accumulated.
            self.last = Some((x, y));
            return None;
        }
        // The caller warps to the centre, so measure the next delta
        // from there.
        self.last = Some(centre);
        Some((dx.round() as i32, dy.round() as i32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: f32 = 200.0;
    const H: f32 = 100.0;
    // Centre is (100, 50).

    #[test]
    fn unlocked_ignores_motion() {
        let mut m = RelativeMouse::new();
        assert!(!m.is_locked());
        assert_eq!(m.on_move(150.0, 60.0, W, H), None);
    }

    #[test]
    fn first_move_after_lock_is_baseline_only() {
        let mut m = RelativeMouse::new();
        m.lock();
        assert!(m.is_locked());
        // Wherever the pointer is when the mode engages, no jump.
        assert_eq!(m.on_move(190.0, 90.0, W, H), None);
        // Motion is then measured from that baseline.
        assert_eq!(m.on_move(195.0, 85.0, W, H), Some((5, -5)));
    }

    #[test]
    fn deltas_are_measured_from_centre_after_warp() {
        let mut m = RelativeMouse::new();
        m.lock();
        assert_eq!(m.on_move(100.0, 50.0, W, H), None); // baseline at centre
        assert_eq!(m.on_move(110.0, 45.0, W, H), Some((10, -5)));
        // The caller warped the pointer to the centre; the echo event at
        // the centre is not motion.
        assert_eq!(m.on_move(100.0, 50.0, W, H), None);
        // The next real motion is measured from the centre again.
        assert_eq!(m.on_move(103.0, 53.0, W, H), Some((3, 3)));
        assert_eq!(m.on_move(100.0, 50.0, W, H), None);
    }

    #[test]
    fn edges_report_full_delta_to_the_border() {
        let mut m = RelativeMouse::new();
        m.lock();
        assert_eq!(m.on_move(100.0, 50.0, W, H), None);
        // Pointer slammed to the top-left corner (e.g. confinement
        // clipped it before the warp happened).
        assert_eq!(m.on_move(0.0, 0.0, W, H), Some((-100, -50)));
        assert_eq!(m.on_move(100.0, 50.0, W, H), None); // warp echo
        assert_eq!(m.on_move(199.0, 99.0, W, H), Some((99, 49)));
    }

    #[test]
    fn unlock_stops_and_relock_rebaselines() {
        let mut m = RelativeMouse::new();
        m.lock();
        assert_eq!(m.on_move(100.0, 50.0, W, H), None);
        m.unlock();
        assert_eq!(m.on_move(150.0, 50.0, W, H), None);
        m.lock();
        // No delta carried over from before the unlock.
        assert_eq!(m.on_move(150.0, 50.0, W, H), None);
        assert_eq!(m.on_move(155.0, 50.0, W, H), Some((5, 0)));
    }

    #[test]
    fn degenerate_views_and_positions_are_ignored() {
        let mut m = RelativeMouse::new();
        m.lock();
        assert_eq!(m.on_move(0.0, 0.0, 0.0, 0.0), None);
        assert_eq!(m.on_move(0.0, 0.0, 1.0, H), None);
        assert_eq!(m.on_move(f32::NAN, 0.0, W, H), None);
        assert_eq!(m.on_move(0.0, f32::INFINITY, W, H), None);
        // Still functional afterwards.
        assert_eq!(m.on_move(100.0, 50.0, W, H), None);
        assert_eq!(m.on_move(101.0, 50.0, W, H), Some((1, 0)));
    }
}

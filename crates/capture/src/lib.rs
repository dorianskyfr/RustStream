//! Screen capture.
//!
//! [`FrameSource`] produces tightly packed BGRA frames. Implementations:
//!
//! * [`dxgi::DxgiCapture`] (Windows): DXGI Desktop Duplication. The current
//!   implementation copies the desktop texture to a staging texture and reads
//!   it back to system memory because the only encoder implemented so far is
//!   the software OpenH264 fallback. The hardware-encoder backends will consume
//!   the GPU texture directly instead (see ARCHITECTURE.md).
//! * [`TestPattern`]: deterministic synthetic frames for tests and benchmarks
//!   on machines without a desktop (CI). It is never used for real sessions.

use std::time::{Duration, Instant};

mod cursor;
#[cfg(windows)]
pub mod dxgi;
mod pattern;
#[cfg_attr(not(windows), allow(dead_code))]
mod rotate;
mod scale;

pub use cursor::{color_to_rgba, monochrome_to_rgba};
pub use pattern::TestPattern;
pub use rotate::Rotation;
pub use scale::{scale_bgra, target_size};

/// One captured frame. `data` is BGRA8, `width * 4` bytes per row, and both
/// dimensions are even (odd desktop sizes are cropped by one pixel because
/// 4:2:0 encoders require even sizes).
#[derive(Debug)]
pub struct Frame<'a> {
    pub width: u32,
    pub height: u32,
    pub data: &'a [u8],
    pub captured_at: Instant,
}

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("display {0} not found")]
    DisplayNotFound(u32),
    /// The desktop switched (UAC prompt, lock screen, mode change, full-screen
    /// exclusive app…). The source re-initialises itself on the next call.
    #[error("capture access lost, re-initialising")]
    AccessLost,
    #[error("unsupported desktop format: {0}")]
    UnsupportedFormat(String),
    #[error("capture is not supported on this platform")]
    Unsupported,
    #[error("system error: {0}")]
    System(String),
}

/// A converted cursor shape (tightly packed RGBA8), as reported by
/// [`FrameSource::cursor_state`] when the host pointer shape changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShape {
    pub width: u32,
    pub height: u32,
    /// Hotspot offset from the shape's top-left corner, in pixels.
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    /// `width * height * 4` bytes of RGBA8.
    pub rgba: Vec<u8>,
}

/// The host pointer state known to a [`FrameSource`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorUpdate {
    /// Position in display pixels (top-left origin of the captured
    /// display). Callers normalise it over the display size before sending
    /// it anywhere.
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    /// Bumped every time a new shape is converted. Lets callers tell a
    /// shape change apart from a plain position update.
    pub shape_generation: u64,
    /// The new shape, present only on the first
    /// [`FrameSource::cursor_state`] call after `shape_generation`
    /// changed; `None` on later calls with the same generation.
    pub shape: Option<CursorShape>,
}

/// A source of desktop frames. Not shared between threads: a capture
/// pipeline owns it on a dedicated thread.
pub trait FrameSource: Send {
    /// Current frame size (even dimensions).
    fn size(&self) -> (u32, u32);

    /// Waits up to `timeout` for a new frame. Returns `Ok(None)` when the
    /// screen did not change. Callers that need a picture anyway (keyframe
    /// request) use [`FrameSource::last_frame`].
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame<'_>>, CaptureError>;

    /// The most recent frame returned by `next_frame`, if any.
    fn last_frame(&self) -> Option<Frame<'_>>;

    /// Latest known host pointer state, if this source reports one.
    /// Updated by `next_frame` (a pointer-only desktop change updates the
    /// cursor even though it produces no frame). Sources without pointer
    /// reporting return `None`, always.
    fn cursor_state(&self) -> Option<CursorUpdate> {
        None
    }

    /// Human-readable description for logs and the UI.
    fn describe(&self) -> String;
}

/// A display that can be captured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayDesc {
    /// Index used to select the display (stable while the configuration
    /// does not change).
    pub index: u32,
    pub name: String,
    pub adapter: String,
    /// Position in the virtual desktop (pixels).
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub primary: bool,
}

/// Lists displays attached to the desktop.
pub fn list_displays() -> Result<Vec<DisplayDesc>, CaptureError> {
    #[cfg(windows)]
    {
        dxgi::list_displays()
    }
    #[cfg(not(windows))]
    {
        Err(CaptureError::Unsupported)
    }
}

/// Opens the capture of display `index` with the best backend available.
pub fn open_display(index: u32) -> Result<Box<dyn FrameSource>, CaptureError> {
    #[cfg(windows)]
    {
        Ok(Box::new(dxgi::DxgiCapture::new(index)?))
    }
    #[cfg(not(windows))]
    {
        let _ = index;
        Err(CaptureError::Unsupported)
    }
}

/// Rounds a dimension down to an even value (minimum 2).
pub(crate) fn even(v: u32) -> u32 {
    (v & !1).max(2)
}

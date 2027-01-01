//! Audio pipeline for RustStream.
//!
//! The wire format is fixed by the protocol (see
//! `ruststream_protocol::audio`): **48 kHz, stereo, 20 ms frames**
//! (960 samples per channel), one Opus packet per frame. Everything in
//! this crate serves that format:
//!
//! * [`convert`]: sample-format and channel conversion, plus the
//!   capture/playback converters that chain conversion, resampling and
//!   frame splitting around a platform device format.
//! * [`resample`]: a small portable linear resampler (quality is
//!   documented as a known limitation; the common Windows mix formats
//!   are already 48 kHz, in which case it is an exact pass-through).
//! * [`codec`]: Opus encoder/decoder wrappers (128 kbit/s, PLC).
//! * [`jitter`]: the receiver-side jitter buffer keyed by frame `seq`.
//! * [`run_capture`] / [`run_playback`]: platform entry points. On
//!   Windows they drive WASAPI (system loopback capture on the default
//!   render endpoint, playback on the default render endpoint); on
//!   other platforms they return [`AudioError::Unsupported`].

pub mod codec;
pub mod convert;
pub mod jitter;
pub mod resample;

#[cfg(windows)]
mod wasapi;
#[cfg(windows)]
mod wasapi_capture;
#[cfg(windows)]
mod wasapi_play;

use std::sync::atomic::AtomicBool;

/// Negotiated sample rate (Hz). Fixed by the protocol.
pub const SAMPLE_RATE: u32 = 48_000;
/// Negotiated channel count. Fixed by the protocol.
pub const CHANNELS: usize = 2;
/// Samples per channel in one frame (20 ms at 48 kHz).
pub const FRAME_SAMPLES: usize = 960;
/// Interleaved samples in one frame.
pub const FRAME_LEN: usize = FRAME_SAMPLES * CHANNELS;
/// One frame of interleaved stereo `f32` samples at 48 kHz.
pub type Frame = [f32; FRAME_LEN];

/// Errors of the audio layer.
#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("opus error: {0}")]
    Opus(#[from] opus::Error),
    #[error("audio is not supported on this platform")]
    Unsupported,
    #[error("audio device error: {0}")]
    Device(String),
    #[error("invalid frame: {0}")]
    InvalidFrame(&'static str),
}

pub type Result<T> = std::result::Result<T, AudioError>;

/// Captures the system audio (WASAPI loopback on Windows) and calls
/// `on_frame` with each complete 20 ms frame of 48 kHz stereo `f32`
/// samples until `stop` is set or the device fails.
///
/// Blocking: run on a dedicated thread. A device failure ends the call
/// with an error; callers log it and let the session continue without
/// audio.
pub fn run_capture(stop: &AtomicBool, on_frame: impl FnMut(&Frame)) -> Result<()> {
    #[cfg(windows)]
    {
        wasapi_capture::run(stop, on_frame)
    }
    #[cfg(not(windows))]
    {
        let _ = on_frame;
        let _ = stop;
        Err(AudioError::Unsupported)
    }
}

/// Plays 48 kHz stereo `f32` frames (WASAPI render on Windows) until
/// `stop` is set or the device fails.
///
/// Blocking: run on a dedicated thread. Whenever the internal buffer
/// runs low, `fill` is called with a frame to overwrite: it must write
/// a full 20 ms frame (decoded audio, PLC output, or silence).
pub fn run_playback(stop: &AtomicBool, fill: impl FnMut(&mut Frame)) -> Result<()> {
    #[cfg(windows)]
    {
        wasapi_play::run(stop, fill)
    }
    #[cfg(not(windows))]
    {
        let _ = fill;
        let _ = stop;
        Err(AudioError::Unsupported)
    }
}

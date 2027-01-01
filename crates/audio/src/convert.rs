//! Sample-format and channel conversion, and the two converters that
//! adapt a platform device format to (capture) or from (playback) the
//! negotiated wire format: 48 kHz stereo `f32`, 20 ms frames.
//!
//! Channel rules (deliberately simple, and the same in both directions
//! where applicable):
//! * mono → stereo: the sample is duplicated on both channels;
//! * stereo → stereo: identity;
//! * more than 2 channels → stereo: only L/R are kept (surround beds are
//!   not downmixed);
//! * stereo → mono (playback on a mono device): L/R are averaged;
//! * stereo → more channels (playback): L/R are written, the rest is 0.

use crate::resample::LinearResampler;
use crate::{AudioError, FRAME_LEN, Frame, Result, SAMPLE_RATE};

/// Converts one `f32` sample to `i16`, clamping to `[-1, 1]`.
/// Non-finite values become silence.
pub fn f32_to_i16(x: f32) -> i16 {
    if !x.is_finite() {
        return 0;
    }
    (x.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16
}

/// Converts one `i16` sample to `f32` in `[-1, 1)`.
pub fn i16_to_f32(x: i16) -> f32 {
    f32::from(x) / 32_768.0
}

/// Converts interleaved `i16` samples to `f32`, appending to `out`.
pub fn i16_to_f32_slice(src: &[i16], out: &mut Vec<f32>) {
    out.extend(src.iter().map(|&s| i16_to_f32(s)));
}

/// Converts interleaved `f32` samples to `i16`, appending to `out`.
pub fn f32_to_i16_slice(src: &[f32], out: &mut Vec<i16>) {
    out.extend(src.iter().map(|&s| f32_to_i16(s)));
}

/// Converts interleaved samples with `channels` channels per frame to
/// stereo, appending to `out` (which is cleared first if not empty —
/// callers pass a scratch buffer). `src.len()` must be a multiple of
/// `channels`; a trailing partial frame is ignored.
pub fn to_stereo(src: &[f32], channels: usize, out: &mut Vec<f32>) {
    out.clear();
    if channels == 0 {
        return;
    }
    out.reserve(src.len() / channels * 2);
    match channels {
        1 => out.extend(src.iter().flat_map(|&s| [s, s])),
        2 => out.extend_from_slice(src),
        _ => {
            for frame in src.chunks_exact(channels) {
                out.push(frame[0]);
                out.push(frame[1]);
            }
        }
    }
}

/// Converts interleaved stereo samples to `channels` channels per frame,
/// appending to `out`. Same rules as [`to_stereo`], mirrored.
pub fn from_stereo(src: &[f32], channels: usize, out: &mut Vec<f32>) {
    out.clear();
    if channels == 0 {
        return;
    }
    match channels {
        1 => out.extend(src.as_chunks::<2>().0.iter().map(|f| (f[0] + f[1]) * 0.5)),
        2 => out.extend_from_slice(src),
        _ => {
            out.reserve(src.len() / 2 * channels);
            for frame in src.as_chunks::<2>().0 {
                out.push(frame[0]);
                out.push(frame[1]);
                out.resize(out.len() + (channels - 2), 0.0);
            }
        }
    }
}

/// Capture-side converter: device samples (any rate, any channel count,
/// `f32` or `i16`) in, complete 48 kHz stereo frames out.
///
/// The chain is: sample conversion → channel conversion to stereo →
/// linear resampling to 48 kHz → frame accumulation. When the device
/// already runs at 48 kHz the resampler is an exact pass-through.
#[derive(Debug)]
pub struct CaptureConverter {
    channels: usize,
    scratch: Vec<f32>,
    resampler: LinearResampler,
    resampled: Vec<f32>,
    pending: Vec<f32>,
}

impl CaptureConverter {
    /// `in_rate`/`in_channels` describe the device mix format.
    pub fn new(in_rate: u32, in_channels: usize) -> Self {
        Self {
            channels: in_channels,
            scratch: Vec::new(),
            resampler: LinearResampler::new(in_rate, SAMPLE_RATE, 2),
            resampled: Vec::new(),
            pending: Vec::new(),
        }
    }

    /// Pushes interleaved `f32` device samples; complete frames are
    /// appended to `frames`.
    pub fn push_f32(&mut self, src: &[f32], frames: &mut Vec<Frame>) {
        to_stereo(src, self.channels, &mut self.scratch);
        self.finish(frames);
    }

    /// Pushes interleaved `i16` device samples; complete frames are
    /// appended to `frames`.
    pub fn push_i16(&mut self, src: &[i16], frames: &mut Vec<Frame>) {
        self.scratch.clear();
        i16_to_f32_slice(src, &mut self.scratch);
        let stereo = std::mem::take(&mut self.scratch);
        to_stereo(&stereo, self.channels, &mut self.scratch);
        self.finish(frames);
    }

    fn finish(&mut self, frames: &mut Vec<Frame>) {
        self.resampler.process(&self.scratch, &mut self.resampled);
        self.pending.extend_from_slice(&self.resampled);
        while self.pending.len() >= FRAME_LEN {
            let mut frame = [0.0f32; FRAME_LEN];
            frame.copy_from_slice(&self.pending[..FRAME_LEN]);
            self.pending.drain(..FRAME_LEN);
            frames.push(frame);
        }
    }
}

/// Playback-side converter: 48 kHz stereo frames in, device samples
/// (device rate and channel count) queued for the render loop.
///
/// The chain is the mirror of [`CaptureConverter`]: resampling from
/// 48 kHz to the device rate first (still stereo), then channel
/// conversion to the device channel count.
#[derive(Debug)]
pub struct PlaybackConverter {
    channels: usize,
    resampler: LinearResampler,
    resampled: Vec<f32>,
    queue: Vec<f32>,
}

impl PlaybackConverter {
    /// `out_rate`/`out_channels` describe the device mix format.
    pub fn new(out_rate: u32, out_channels: usize) -> Self {
        Self {
            channels: out_channels,
            resampler: LinearResampler::new(SAMPLE_RATE, out_rate, 2),
            resampled: Vec::new(),
            queue: Vec::new(),
        }
    }

    /// Queues one 48 kHz stereo frame for playback.
    pub fn push_frame(&mut self, frame: &Frame) {
        self.resampler.process(frame, &mut self.resampled);
        let mut converted = Vec::new();
        from_stereo(&self.resampled, self.channels, &mut converted);
        self.queue.extend_from_slice(&converted);
    }

    /// Number of device frames (per-channel samples) currently queued.
    pub fn queued_frames(&self) -> usize {
        self.queue.len().checked_div(self.channels).unwrap_or(0)
    }

    /// Drains up to `out.len()` interleaved `f32` device samples into
    /// `out`; the remainder of `out` is zero-filled (silence) so the
    /// render buffer is always fully written.
    pub fn fill_f32(&mut self, out: &mut [f32]) {
        let n = out.len().min(self.queue.len());
        out[..n].copy_from_slice(&self.queue[..n]);
        self.queue.drain(..n);
        out[n..].fill(0.0);
    }

    /// Same as [`PlaybackConverter::fill_f32`], converting to `i16`.
    pub fn fill_i16(&mut self, out: &mut [i16]) {
        let n = out.len().min(self.queue.len());
        for (dst, &src) in out[..n].iter_mut().zip(&self.queue) {
            *dst = f32_to_i16(src);
        }
        self.queue.drain(..n);
        out[n..].fill(0);
    }
}

/// Validates that a device channel count is usable (1..=8).
pub fn check_channels(channels: usize) -> Result<()> {
    if (1..=8).contains(&channels) {
        Ok(())
    } else {
        Err(AudioError::InvalidFrame("unsupported channel count"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FRAME_SAMPLES;

    #[test]
    fn sample_conversion_bounds() {
        assert_eq!(f32_to_i16(0.0), 0);
        assert_eq!(f32_to_i16(1.0), i16::MAX);
        assert_eq!(f32_to_i16(-1.0), -i16::MAX);
        assert_eq!(f32_to_i16(2.0), i16::MAX);
        assert_eq!(f32_to_i16(f32::NAN), 0);
        assert_eq!(i16_to_f32(0), 0.0);
        assert!((i16_to_f32(i16::MAX) - 0.999_97).abs() < 1e-4);
        assert_eq!(i16_to_f32(i16::MIN), -1.0);
        // Round-trip within one LSB.
        for v in [-30_000, -1, 0, 1, 12_345, 30_000] {
            assert!((f32_to_i16(i16_to_f32(v)) - v).abs() <= 1);
        }
    }

    #[test]
    fn channel_conversion() {
        let mut out = Vec::new();
        to_stereo(&[0.5, -0.5], 1, &mut out);
        assert_eq!(out, vec![0.5, 0.5, -0.5, -0.5]);
        to_stereo(&[1.0, 2.0, 3.0, 4.0], 2, &mut out);
        assert_eq!(out, vec![1.0, 2.0, 3.0, 4.0]);
        // 5.1: only L/R survive.
        to_stereo(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], 6, &mut out);
        assert_eq!(out, vec![1.0, 2.0]);

        from_stereo(&[1.0, 3.0], 1, &mut out);
        assert_eq!(out, vec![2.0]);
        from_stereo(&[1.0, 2.0], 4, &mut out);
        assert_eq!(out, vec![1.0, 2.0, 0.0, 0.0]);
    }

    #[test]
    fn capture_converter_identity_rate() {
        // 48 kHz stereo in: frames come out bit-exact, in order.
        let mut conv = CaptureConverter::new(48_000, 2);
        let mut frames = Vec::new();
        let mut input = vec![0.0f32; FRAME_LEN * 2 + 100];
        for (i, s) in input.iter_mut().enumerate() {
            *s = (i as f32) * 0.001 - 1.0;
        }
        conv.push_f32(&input, &mut frames);
        assert_eq!(frames.len(), 2);
        assert_eq!(&frames[0][..], &input[..FRAME_LEN]);
        assert_eq!(&frames[1][..], &input[FRAME_LEN..FRAME_LEN * 2]);
    }

    #[test]
    fn capture_converter_mono_44k1() {
        // 44.1 kHz mono i16: output is 48 kHz stereo; a constant signal
        // stays constant on both channels, and the frame count matches
        // the duration (0.5 s of input ≈ 25 frames, ±1 for resampling
        // edge effects).
        let mut conv = CaptureConverter::new(44_100, 1);
        let mut frames = Vec::new();
        let input = vec![16_384i16; 44_100 / 2];
        conv.push_i16(&input, &mut frames);
        assert!((24..=26).contains(&frames.len()), "got {}", frames.len());
        for f in &frames {
            for pair in f.as_chunks::<2>().0 {
                assert!((pair[0] - 0.5).abs() < 0.01);
                assert_eq!(pair[0], pair[1]);
            }
        }
    }

    #[test]
    fn playback_converter_round_trip_shape() {
        let mut conv = PlaybackConverter::new(48_000, 2);
        let mut frame = [0.0f32; FRAME_LEN];
        frame[0] = 0.75;
        conv.push_frame(&frame);
        // The streaming resampler holds back the very last input
        // sample (documented), so one frame yields 959 samples; the
        // deficit stays at one sample, it does not accumulate.
        assert_eq!(conv.queued_frames(), FRAME_SAMPLES - 1);
        conv.push_frame(&frame);
        assert_eq!(conv.queued_frames(), FRAME_SAMPLES * 2 - 1);
        // A fresh converter for the fill shape: first sample lands
        // first, everything after it is the frame's own silence, and
        // the shortfall is zero-filled.
        let mut conv = PlaybackConverter::new(48_000, 2);
        conv.push_frame(&frame);
        let mut out = vec![0.0f32; FRAME_LEN];
        conv.fill_f32(&mut out);
        assert_eq!(out[0], 0.75);
        assert!(out[1..].iter().all(|&s| s == 0.0));
        // Queue empty: fill is pure silence.
        let mut out = vec![9.0f32; 8];
        conv.fill_f32(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
        // Mono device: L/R averaged.
        let mut mono = PlaybackConverter::new(48_000, 1);
        let mut frame = [0.0f32; FRAME_LEN];
        frame[0] = 1.0;
        frame[1] = 0.0;
        mono.push_frame(&frame);
        let mut out = vec![0.0f32; FRAME_SAMPLES];
        mono.fill_f32(&mut out);
        assert_eq!(out[0], 0.5);
    }
}

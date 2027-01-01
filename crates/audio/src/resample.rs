//! A small portable linear resampler.
//!
//! Known limitation: linear interpolation is the cheapest resampling
//! there is and audibly dulls high frequencies when the ratio is far
//! from 1. It is acceptable here because the overwhelmingly common
//! Windows mix format is already 48 kHz — in which case this resampler
//! is an *exact* pass-through (step 1, fraction always 0) — and the
//! remaining cases (44.1 kHz devices) stay intelligible. A windowed-sinc
//! resampler is the documented upgrade path if quality ever matters
//! more than the dependency.
//!
//! The resampler is streaming: input arrives in arbitrary chunks, the
//! fractional read position and the not-yet-consumed input tail are
//! kept between calls, so chunked and one-shot processing of the same
//! signal produce the same output.

/// Streaming linear resampler for interleaved samples.
#[derive(Debug)]
pub struct LinearResampler {
    step: f64,
    channels: usize,
    /// Interleaved input frames not yet fully consumed.
    buf: Vec<f32>,
    /// Fractional read position, in input frames, relative to `buf`.
    pos: f64,
}

impl LinearResampler {
    /// Creates a resampler from `in_rate` to `out_rate` (Hz) for
    /// interleaved streams of `channels` channels. A zero rate is
    /// treated as "same as the other one" (pass-through).
    pub fn new(in_rate: u32, out_rate: u32, channels: usize) -> Self {
        let step = match (in_rate, out_rate) {
            (0, _) | (_, 0) => 1.0,
            (i, o) => f64::from(i) / f64::from(o),
        };
        Self {
            step,
            channels,
            buf: Vec::new(),
            pos: 0.0,
        }
    }

    /// Appends `input` (interleaved, a multiple of the channel count; a
    /// trailing partial frame is ignored) and writes every output
    /// sample that can now be produced into `out` (cleared first).
    ///
    /// The last input frame is held back until more input arrives,
    /// because interpolating at the read position may need it; this
    /// adds less than one input frame of latency.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        if self.channels == 0 {
            return;
        }
        self.buf.extend_from_slice(input);
        let frames = self.buf.len() / self.channels;
        while (self.pos.floor() as usize) + 1 < frames {
            let i = self.pos.floor() as usize;
            let frac = (self.pos - f64::from(i as u32)) as f32;
            for ch in 0..self.channels {
                let a = self.buf[i * self.channels + ch];
                let b = self.buf[(i + 1) * self.channels + ch];
                out.push(a + (b - a) * frac);
            }
            self.pos += self.step;
        }
        // Drop the fully consumed prefix, keeping the frame the read
        // position sits in (and everything after it).
        let keep_from = self.pos.floor() as usize;
        if keep_from > 0 {
            self.buf.drain(..keep_from * self.channels);
            self.pos -= keep_from as f64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(resampler: &mut LinearResampler, input: &[f32]) -> Vec<f32> {
        let mut out = Vec::new();
        resampler.process(input, &mut out);
        out
    }

    #[test]
    fn identity_rate_is_exact() {
        let mut r = LinearResampler::new(48_000, 48_000, 1);
        let input: Vec<f32> = (0..100).map(|i| i as f32 * 0.01).collect();
        let out = run(&mut r, &input);
        // All but the held-back last sample, bit-exact.
        assert_eq!(out.len(), input.len() - 1);
        assert_eq!(out[..], input[..input.len() - 1]);
    }

    #[test]
    fn doubling_interpolates_midpoints() {
        let mut r = LinearResampler::new(24_000, 48_000, 1);
        let out = run(&mut r, &[0.0, 1.0, 2.0, 3.0]);
        assert_eq!(out, vec![0.0, 0.5, 1.0, 1.5, 2.0, 2.5]);
    }

    #[test]
    fn halving_picks_even_samples() {
        let mut r = LinearResampler::new(96_000, 48_000, 1);
        let out = run(&mut r, &[0.0, 10.0, 1.0, 11.0, 2.0, 12.0, 3.0]);
        assert_eq!(out, vec![0.0, 1.0, 2.0]);
    }

    #[test]
    fn chunked_equals_one_shot() {
        let input: Vec<f32> = (0..500).map(|i| (i as f32 * 0.1).sin()).collect();
        let mut one = LinearResampler::new(44_100, 48_000, 2);
        // Stereo: duplicate the mono probe onto both channels.
        let stereo: Vec<f32> = input.iter().flat_map(|&s| [s, s * 0.5]).collect();
        let whole = run(&mut one, &stereo);
        let mut two = LinearResampler::new(44_100, 48_000, 2);
        let mut chunked = Vec::new();
        for chunk in stereo.chunks(14) {
            chunked.extend(run(&mut two, chunk));
        }
        assert_eq!(whole, chunked);
        // 44.1k → 48k slightly *lengthens* the stream.
        assert!(whole.len() > stereo.len() - 4 && whole.len() < stereo.len() + 100);
    }

    #[test]
    fn channels_are_independent() {
        let mut r = LinearResampler::new(24_000, 48_000, 2);
        // L ramps up, R stays at 1.
        let out = run(&mut r, &[0.0, 1.0, 2.0, 1.0, 4.0, 1.0]);
        assert_eq!(out, vec![0.0, 1.0, 1.0, 1.0, 2.0, 1.0, 3.0, 1.0]);
    }
}

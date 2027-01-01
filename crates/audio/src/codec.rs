//! Opus encoder/decoder wrappers for the negotiated format
//! (48 kHz stereo, 20 ms frames, 128 kbit/s).
//!
//! Application choice: `opus::Application::Audio`, not `LowDelay`.
//! `LowDelay` shaves a few milliseconds of algorithmic delay by
//! restricting the encoder to CELT-only operation, which costs
//! quality on mixed content (voice + music + game audio) at this
//! bitrate. End-to-end latency here is dominated by the 20 ms frame,
//! the jitter buffer and the video pipeline anyway, so the quality
//! trade favours `Audio`.

use crate::{AudioError, FRAME_LEN, Frame, Result, SAMPLE_RATE};

/// Target bitrate for the stereo stream.
pub const OPUS_BITRATE: i32 = 128_000;
/// Largest packet the encoder is allowed to produce (matches the
/// protocol bound in `ruststream_protocol::audio`).
pub const MAX_PACKET: usize = ruststream_protocol::audio::MAX_AUDIO_PACKET;

/// Opus encoder for 20 ms frames of the negotiated format.
#[derive(Debug)]
pub struct OpusEncoder {
    inner: opus::Encoder,
    packet: Vec<u8>,
}

impl OpusEncoder {
    pub fn new() -> Result<Self> {
        let mut inner = opus::Encoder::new(
            SAMPLE_RATE,
            opus::Channels::Stereo,
            opus::Application::Audio,
        )?;
        inner.set_bitrate(opus::Bitrate::Bits(OPUS_BITRATE))?;
        Ok(Self {
            inner,
            packet: vec![0; MAX_PACKET],
        })
    }

    /// Encodes one frame; the returned packet borrows the internal
    /// buffer and is valid until the next call.
    pub fn encode(&mut self, frame: &Frame) -> Result<&[u8]> {
        let n = self.inner.encode_float(frame, &mut self.packet)?;
        Ok(&self.packet[..n])
    }
}

/// Opus decoder with packet-loss concealment.
#[derive(Debug)]
pub struct OpusDecoder {
    inner: opus::Decoder,
    out: Frame,
}

impl OpusDecoder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            inner: opus::Decoder::new(SAMPLE_RATE, opus::Channels::Stereo)?,
            out: [0.0; FRAME_LEN],
        })
    }

    /// Decodes one packet into a full frame. A packet whose duration
    /// differs from 20 ms is rejected: the wire format is fixed, and
    /// silently accepting another duration would desynchronise the
    /// playback clock.
    pub fn decode(&mut self, packet: &[u8]) -> Result<&Frame> {
        if packet.is_empty() {
            return Err(AudioError::InvalidFrame("empty opus packet"));
        }
        let n = self.inner.decode_float(packet, &mut self.out, false)?;
        if n != crate::FRAME_SAMPLES {
            return Err(AudioError::InvalidFrame("unexpected opus frame duration"));
        }
        Ok(&self.out)
    }

    /// Produces one frame of packet-loss concealment (the decoder's
    /// own extrapolation from the previous audio — much less jarring
    /// than a 20 ms hole of silence).
    pub fn conceal(&mut self) -> Result<&Frame> {
        // An empty input slice is libopus' packet-loss signal.
        let n = self.inner.decode_float(&[], &mut self.out, false)?;
        if n != crate::FRAME_SAMPLES {
            return Err(AudioError::InvalidFrame("unexpected PLC duration"));
        }
        Ok(&self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone_frame(phase: usize) -> Frame {
        let mut frame = [0.0f32; FRAME_LEN];
        for i in 0..crate::FRAME_SAMPLES {
            let t = (phase + i) as f32 / SAMPLE_RATE as f32;
            let s = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.5;
            frame[i * 2] = s;
            frame[i * 2 + 1] = s * 0.5;
        }
        frame
    }

    #[test]
    fn roundtrip_tone_is_close() {
        let mut enc = OpusEncoder::new().expect("encoder");
        let mut dec = OpusDecoder::new().expect("decoder");
        // Encode a continuous tone, decode it, then compare the two
        // streams at the best alignment: the codec adds a fixed delay
        // (lookahead), so a naive sample-by-sample comparison against
        // the unshifted source would measure the delay, not the codec.
        let frames = 6;
        let mut src = Vec::new();
        let mut dst = Vec::new();
        for k in 0..frames {
            let frame = tone_frame(k * crate::FRAME_SAMPLES);
            src.extend_from_slice(&frame);
            let packet = enc.encode(&frame).expect("encode").to_vec();
            assert!(!packet.is_empty() && packet.len() <= MAX_PACKET);
            dst.extend_from_slice(dec.decode(&packet).expect("decode"));
        }
        let mut best = f32::MAX;
        for shift in -(FRAME_LEN as isize)..=(FRAME_LEN as isize) {
            let (mut err, mut n) = (0.0f32, 0usize);
            for (i, &d) in dst.iter().enumerate() {
                let j = i as isize + shift;
                if j < 0 || j as usize >= src.len() {
                    continue;
                }
                err += (d - src[j as usize]).abs();
                n += 1;
            }
            if n > 0 {
                best = best.min(err / n as f32);
            }
        }
        assert!(best < 0.05, "best aligned mean abs error {best}");
        // The loud channel must be roughly twice the quiet one.
        let l: f32 = dst.iter().step_by(2).map(|s| s.abs()).sum();
        let r: f32 = dst.iter().skip(1).step_by(2).map(|s| s.abs()).sum();
        assert!(l > r * 1.5, "L {l} vs R {r}");
    }

    #[test]
    fn conceal_after_loss_continues() {
        let mut enc = OpusEncoder::new().expect("encoder");
        let mut dec = OpusDecoder::new().expect("decoder");
        let frame = tone_frame(0);
        let packet = enc.encode(&frame).expect("encode").to_vec();
        let _ = dec.decode(&packet).expect("decode");
        // PLC produces a full, non-silent frame (extrapolated tone)…
        let plc = *dec.conceal().expect("conceal");
        assert!(plc.iter().any(|&s| s.abs() > 0.01));
        // …and the decoder still accepts the next real packet.
        let packet = enc.encode(&frame).expect("encode").to_vec();
        let _ = dec.decode(&packet).expect("decode after PLC");
    }

    #[test]
    fn rejects_bad_packets() {
        let mut dec = OpusDecoder::new().expect("decoder");
        assert!(dec.decode(&[]).is_err());
        assert!(dec.decode(&[0xFF; 3]).is_err());
    }
}

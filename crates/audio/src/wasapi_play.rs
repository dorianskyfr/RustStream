//! WASAPI playback on the default render endpoint (Windows only).
//!
//! The caller supplies 20 ms frames of the negotiated format through
//! the `fill` callback; this module converts them to the device mix
//! format with the portable
//! [`PlaybackConverter`](crate::convert::PlaybackConverter) and feeds
//! the render buffer, polling the engine padding every few
//! milliseconds. The converter is kept topped up to roughly three
//! frames (~60 ms) so a late callback costs latency, not a glitch.
//!
//! **Type-checked for `x86_64-pc-windows-msvc`, never run** — to be
//! validated by the Windows CI and a real session (see PROGRESS.md).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::Win32::Media::Audio::IAudioRenderClient;

use crate::convert::PlaybackConverter;
use crate::wasapi::{ComGuard, SampleKind, device_error, open_default_client};
use crate::{FRAME_LEN, Frame, Result};

/// Buffer requested from the audio engine: 200 ms (in
/// hundred-nanoseconds) — the jitter buffer upstream is 200 ms too,
/// and this buffer only has to absorb scheduling jitter.
const BUFFER_HNS: i64 = 2_000_000;
const POLL: Duration = Duration::from_millis(5);

pub fn run(stop: &AtomicBool, mut fill: impl FnMut(&mut Frame)) -> Result<()> {
    let _com = ComGuard::init()?;
    let (client, format) = open_default_client(0, BUFFER_HNS)?;
    // SAFETY: valid initialised client; the returned service is owned.
    let render: IAudioRenderClient = unsafe { client.GetService() }.map_err(device_error)?;
    // SAFETY: valid initialised client.
    let buffer_frames = unsafe { client.GetBufferSize() }.map_err(device_error)?;
    let mut converter = PlaybackConverter::new(format.rate, format.channels);
    // Keep ≈60 ms of converted audio queued at all times.
    let low_water = (format.rate as usize / 50) * 3;
    let mut frame: Frame = [0.0; FRAME_LEN];
    let mut f32_out: Vec<f32> = Vec::new();
    let mut i16_out: Vec<i16> = Vec::new();

    // SAFETY: valid client, not yet started.
    unsafe { client.Start() }.map_err(device_error)?;
    let result = loop {
        if stop.load(Ordering::Acquire) {
            break Ok(());
        }
        while converter.queued_frames() < low_water && !stop.load(Ordering::Acquire) {
            fill(&mut frame);
            converter.push_frame(&frame);
        }
        // SAFETY: valid started client.
        let padding = match unsafe { client.GetCurrentPadding() } {
            Ok(p) => p,
            Err(e) => break Err(device_error(e)),
        };
        let available = buffer_frames.saturating_sub(padding);
        if available == 0 {
            std::thread::sleep(POLL);
            continue;
        }
        // SAFETY: valid render client; the returned buffer holds
        // `available * block_align` bytes until ReleaseBuffer.
        let data = match unsafe { render.GetBuffer(available) } {
            Ok(d) => d,
            Err(e) => break Err(device_error(e)),
        };
        let byte_len = (available as usize) * format.block_align;
        // SAFETY: see above; the slice is written in full (the
        // converter zero-fills any shortfall) and not used after
        // ReleaseBuffer.
        let out = unsafe { core::slice::from_raw_parts_mut(data, byte_len) };
        match format.kind {
            SampleKind::F32 => {
                f32_out.clear();
                f32_out.resize((available as usize) * format.channels, 0.0);
                converter.fill_f32(&mut f32_out);
                for (dst, src) in out.as_chunks_mut::<4>().0.iter_mut().zip(&f32_out) {
                    dst.copy_from_slice(&src.to_le_bytes());
                }
            }
            SampleKind::I16 => {
                i16_out.clear();
                i16_out.resize((available as usize) * format.channels, 0);
                converter.fill_i16(&mut i16_out);
                for (dst, src) in out.as_chunks_mut::<2>().0.iter_mut().zip(&i16_out) {
                    dst.copy_from_slice(&src.to_le_bytes());
                }
            }
        }
        // SAFETY: paired with the successful GetBuffer above.
        if let Err(e) = unsafe { render.ReleaseBuffer(available, 0) } {
            break Err(device_error(e));
        }
    };
    // SAFETY: valid client; stopping twice is a no-op error, ignored.
    let _ = unsafe { client.Stop() };
    result
}

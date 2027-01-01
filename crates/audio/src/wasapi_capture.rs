//! WASAPI loopback capture of the system audio (Windows only).
//!
//! Captures what the default render endpoint is playing, converts it
//! to the negotiated format with the portable
//! [`CaptureConverter`](crate::convert::CaptureConverter) and hands
//! complete 20 ms frames to the caller.
//!
//! The polling loop (10 ms) is deliberately simple: packet-driven
//! event mode would save a timer wakeup, at the cost of considerably
//! more COM plumbing; at audio rates the poll is negligible.
//!
//! **Type-checked for `x86_64-pc-windows-msvc`, never run** — to be
//! validated by the Windows CI and a real session (see PROGRESS.md).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient,
};

use crate::convert::CaptureConverter;
use crate::wasapi::{ComGuard, SampleKind, device_error, open_default_client};
use crate::{Frame, Result};

/// Buffer requested from the audio engine: 100 ms (in
/// hundred-nanoseconds), several poll intervals of headroom.
const BUFFER_HNS: i64 = 1_000_000;
const POLL: Duration = Duration::from_millis(10);

pub fn run(stop: &AtomicBool, mut on_frame: impl FnMut(&Frame)) -> Result<()> {
    let _com = ComGuard::init()?;
    let (client, format) = open_default_client(AUDCLNT_STREAMFLAGS_LOOPBACK, BUFFER_HNS)?;
    // SAFETY: valid initialised client; the returned service is owned.
    let capture: IAudioCaptureClient = unsafe { client.GetService() }.map_err(device_error)?;
    let mut converter = CaptureConverter::new(format.rate, format.channels);
    let mut frames: Vec<Frame> = Vec::new();
    let mut f32_samples: Vec<f32> = Vec::new();
    let mut i16_samples: Vec<i16> = Vec::new();

    // SAFETY: valid client, not yet started.
    unsafe { client.Start() }.map_err(device_error)?;
    let result = loop {
        if stop.load(Ordering::Acquire) {
            break Ok(());
        }
        // SAFETY: valid capture client.
        let packet_frames = match unsafe { capture.GetNextPacketSize() } {
            Ok(n) => n,
            Err(e) => break Err(device_error(e)),
        };
        if packet_frames == 0 {
            std::thread::sleep(POLL);
            continue;
        }
        let mut data: *mut u8 = core::ptr::null_mut();
        let mut count: u32 = 0;
        let mut flags: u32 = 0;
        // SAFETY: out-parameters are live locals; the buffer stays
        // valid until ReleaseBuffer below.
        if let Err(e) = unsafe { capture.GetBuffer(&mut data, &mut count, &mut flags, None, None) }
        {
            break Err(device_error(e));
        }
        // Copy the packet out *before* releasing it.
        let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
        let samples = (count as usize) * format.channels;
        if silent || data.is_null() {
            match format.kind {
                SampleKind::F32 => {
                    f32_samples.clear();
                    f32_samples.resize(samples, 0.0);
                    converter.push_f32(&f32_samples, &mut frames);
                }
                SampleKind::I16 => {
                    i16_samples.clear();
                    i16_samples.resize(samples, 0);
                    converter.push_i16(&i16_samples, &mut frames);
                }
            }
        } else {
            // SAFETY: `data` points to `count * block_align` bytes
            // owned by the audio engine until ReleaseBuffer.
            let bytes =
                unsafe { core::slice::from_raw_parts(data, (count as usize) * format.block_align) };
            match format.kind {
                SampleKind::F32 => {
                    f32_samples.clear();
                    f32_samples.extend(
                        bytes
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .map(|b| f32::from_le_bytes(*b)),
                    );
                    converter.push_f32(&f32_samples, &mut frames);
                }
                SampleKind::I16 => {
                    i16_samples.clear();
                    i16_samples.extend(
                        bytes
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|b| i16::from_le_bytes(*b)),
                    );
                    converter.push_i16(&i16_samples, &mut frames);
                }
            }
        }
        // SAFETY: paired with the successful GetBuffer above; `bytes`
        // and the sample copies derived from it are not used after.
        if let Err(e) = unsafe { capture.ReleaseBuffer(count) } {
            break Err(device_error(e));
        }
        for frame in frames.drain(..) {
            on_frame(&frame);
        }
    };
    // SAFETY: valid client; stopping an already-stopped client is a
    // no-op error we deliberately ignore on the way out.
    let _ = unsafe { client.Stop() };
    result
}

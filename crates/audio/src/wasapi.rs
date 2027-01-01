//! Shared WASAPI plumbing for the capture and playback modules
//! (Windows only): COM initialisation on the audio thread, opening
//! the default render endpoint, and parsing its mix format.
//!
//! All `unsafe` blocks are COM calls through the `windows` crate;
//! every interface is owned by its RAII wrapper, and the mix-format
//! pointer returned by `GetMixFormat` is copied out and freed with
//! `CoTaskMemFree` before this module returns.

use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, eConsole, eRender,
};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::core::Error as WinError;

use crate::{AudioError, Result};

/// `WAVE_FORMAT_EXTENSIBLE` (the `windows` crate only exposes the PCM
/// and IEEE-float tags as constants in the modules we enable).
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// Converts a `windows` error into this crate's device error.
pub fn device_error(e: WinError) -> AudioError {
    AudioError::Device(e.to_string())
}

/// Initialises COM (MTA) on the calling thread; uninitialises on drop
/// if this guard performed the initialisation. A thread that is
/// already initialised with another model (`RPC_E_CHANGED_MODE`) is
/// used as-is — WASAPI works under STA too — and is *not*
/// uninitialised by the guard.
#[derive(Debug)]
pub struct ComGuard(bool);

impl ComGuard {
    pub fn init() -> Result<Self> {
        // SAFETY: plain COM initialisation for this thread; the
        // reserved pointer is null as required.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self(false))
        } else {
            Err(AudioError::Device(format!("CoInitializeEx failed: {hr:?}")))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: paired with the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
    }
}

/// Sample encoding of a device mix format (the two encodings WASAPI
/// shared mode realistically produces).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleKind {
    F32,
    I16,
}

/// The parts of a device mix format the converters need.
#[derive(Debug, Clone, Copy)]
pub struct MixFormat {
    pub rate: u32,
    pub channels: usize,
    pub kind: SampleKind,
    /// Bytes per sample frame (all channels), for buffer sizing.
    pub block_align: usize,
}

fn parse_mix_format(ptr: *const WAVEFORMATEX) -> Result<MixFormat> {
    // SAFETY: `ptr` is the `GetMixFormat` result, alive until the
    // caller frees it. Both structs are `packed(1)`, so every field
    // is copied out into a plain local first — no reference to a
    // packed field is ever created.
    let format = unsafe { *ptr };
    let tag = format.wFormatTag;
    let bits = format.wBitsPerSample;
    let channels = format.nChannels as usize;
    let rate = format.nSamplesPerSec;
    let block_align = format.nBlockAlign as usize;
    let sub_format = if tag == WAVE_FORMAT_EXTENSIBLE {
        // SAFETY: an extensible format block is at least
        // WAVEFORMATEXTENSIBLE large; copied out like above.
        let ext = unsafe { *(ptr as *const WAVEFORMATEXTENSIBLE) };
        Some(ext.SubFormat)
    } else {
        None
    };
    let kind = match tag {
        tag if tag == WAVE_FORMAT_IEEE_FLOAT as u16 => {
            if bits == 32 {
                SampleKind::F32
            } else {
                return Err(AudioError::Device(format!(
                    "unsupported float sample size: {bits} bits"
                )));
            }
        }
        tag if tag == windows::Win32::Media::Audio::WAVE_FORMAT_PCM as u16 => {
            if bits == 16 {
                SampleKind::I16
            } else {
                return Err(AudioError::Device(format!(
                    "unsupported PCM sample size: {bits} bits"
                )));
            }
        }
        WAVE_FORMAT_EXTENSIBLE => match sub_format {
            Some(g) if g == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 => SampleKind::F32,
            Some(g)
                if g == windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM
                    && bits == 16 =>
            {
                SampleKind::I16
            }
            _ => {
                return Err(AudioError::Device(
                    "unsupported extensible mix format subtype".into(),
                ));
            }
        },
        tag => {
            return Err(AudioError::Device(format!(
                "unsupported mix format tag: {tag:#x}"
            )));
        }
    };
    crate::convert::check_channels(channels)?;
    Ok(MixFormat {
        rate,
        channels,
        kind,
        block_align,
    })
}

/// Opens the default render endpoint (eConsole), initialises its
/// audio client in shared mode with `stream_flags` and a buffer of
/// `buffer_hns` hundred-nanoseconds, and returns the client with the
/// parsed mix format.
pub fn open_default_client(
    stream_flags: u32,
    buffer_hns: i64,
) -> Result<(IAudioClient, MixFormat)> {
    // SAFETY: class creation through COM; the returned interface is owned.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(device_error)?;
    // SAFETY: the enumerator is valid; the returned device is owned.
    let device =
        unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(device_error)?;
    // SAFETY: valid device; the returned client is owned.
    let client: IAudioClient =
        unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(device_error)?;
    // SAFETY: valid client; the returned pointer is owned by us and
    // freed below on every path.
    let mix_ptr = unsafe { client.GetMixFormat() }.map_err(device_error)?;
    let parsed = parse_mix_format(mix_ptr);
    let init = if parsed.is_ok() {
        // SAFETY: valid client and mix format pointer (still alive
        // here); shared mode, no session GUID.
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                stream_flags,
                buffer_hns,
                0,
                mix_ptr,
                None,
            )
        }
        .map_err(device_error)
    } else {
        Ok(())
    };
    // SAFETY: `mix_ptr` came from GetMixFormat (CoTaskMem allocation)
    // and is not used after this point.
    unsafe { CoTaskMemFree(Some(mix_ptr as *const core::ffi::c_void)) };
    init?;
    Ok((client, parsed?))
}

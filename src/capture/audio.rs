//! WASAPI audio capture (system loopback & microphone) with strict `WAVEFORMATEXTENSIBLE`
//! decoding, `ComGuard` discipline, QPC timestamp alignment, and explicit
//! `AUDCLNT_E_DEVICE_INVALIDATED` recovery.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use parking_lot::Mutex;
use windows::core::{implement, GUID, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, PROPERTYKEY, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, EDataFlow, ERole, IAudioCaptureClient, IAudioClient,
    IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::{
    KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ};
use windows::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE,
};

use crate::clock::QpcClock;
use crate::platform::com::ComGuard;
use crate::platform::win32::{to_wide_null, Win32Error};

/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` (`{00000003-0000-0010-8000-00aa00389b71}`).
pub const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
/// `KSDATAFORMAT_SUBTYPE_PCM` (`{00000001-0000-0010-8000-00aa00389b71}`).
pub const SUBTYPE_PCM: GUID = KSDATAFORMAT_SUBTYPE_PCM;

const WAVE_FORMAT_EXTENSIBLE_EXTRA_SIZE: u16 = 22;
const DEFAULT_BUFFER_DURATION_100NS: i64 = 1_000_000; // 100 ms shared-mode ring buffer

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSourceKind {
    SystemLoopback,
    Microphone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    /// 32-bit IEEE 754 floating-point samples in `[-1.0, 1.0]`.
    F32,
    /// 16-bit signed little-endian integer PCM.
    I16,
    /// 24-bit packed (3 bytes per sample) signed little-endian integer PCM.
    I24Packed,
    /// 32-bit signed little-endian integer container (covers both true 32-bit PCM and 24-in-32 MSB-aligned PCM).
    I32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedWaveFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub block_align: u16,
    pub bits_per_sample: u16,
    pub valid_bits_per_sample: u16,
    pub sample_format: SampleFormat,
}

#[derive(Debug, Clone)]
pub enum AudioError {
    Com(String),
    Win32(Win32Error),
    UnsupportedFormat(String),
    InvalidBufferLength { expected: usize, actual: usize },
}

impl std::fmt::Display for AudioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Com(msg) => write!(f, "audio COM error: {msg}"),
            Self::Win32(err) => write!(f, "{err}"),
            Self::UnsupportedFormat(msg) => write!(f, "unsupported WASAPI audio format: {msg}"),
            Self::InvalidBufferLength { expected, actual } => write!(
                f,
                "WASAPI buffer too small: expected at least {expected} bytes, got {actual}"
            ),
        }
    }
}

impl std::error::Error for AudioError {}

impl From<Win32Error> for AudioError {
    fn from(value: Win32Error) -> Self {
        Self::Win32(value)
    }
}

/// Strictly decodes a `WAVEFORMATEX` (and optional `WAVEFORMATEXTENSIBLE` payload) into a
/// validated `ParsedWaveFormat`. Never assumes `wBitsPerSample == 32` implies `f32`.
pub fn parse_wave_format(
    base: &WAVEFORMATEX,
    extensible: Option<&WAVEFORMATEXTENSIBLE>,
) -> Result<ParsedWaveFormat, AudioError> {
    let channels = base.nChannels;
    let sample_rate = base.nSamplesPerSec;
    let bits_per_sample = base.wBitsPerSample;
    let block_align = base.nBlockAlign;
    let format_tag = base.wFormatTag as u32;

    if channels == 0 || sample_rate == 0 {
        return Err(AudioError::UnsupportedFormat(format!(
            "zero channels ({channels}) or sample_rate ({sample_rate})"
        )));
    }

    let expected_block_align = (channels as u32)
        .checked_mul((bits_per_sample as u32) / 8)
        .filter(|&b| b > 0 && b <= u16::MAX as u32)
        .ok_or_else(|| {
            AudioError::UnsupportedFormat(format!(
                "invalid bits_per_sample={bits_per_sample} for channels={channels}"
            ))
        })? as u16;

    if !bits_per_sample.is_multiple_of(8) || block_align != expected_block_align {
        return Err(AudioError::UnsupportedFormat(format!(
            "inconsistent block_align={block_align} (expected {expected_block_align} for {channels}ch x {bits_per_sample}b)"
        )));
    }

    let (sample_format, valid_bits_per_sample) = if format_tag == WAVE_FORMAT_IEEE_FLOAT {
        if bits_per_sample != 32 {
            return Err(AudioError::UnsupportedFormat(format!(
                "WAVE_FORMAT_IEEE_FLOAT requires 32-bit samples, got {bits_per_sample}"
            )));
        }
        (SampleFormat::F32, 32)
    } else if format_tag == WAVE_FORMAT_PCM {
        let fmt = match bits_per_sample {
            16 => SampleFormat::I16,
            24 => SampleFormat::I24Packed,
            32 => SampleFormat::I32,
            other => {
                return Err(AudioError::UnsupportedFormat(format!(
                    "unsupported WAVE_FORMAT_PCM bit depth: {other}"
                )));
            }
        };
        (fmt, bits_per_sample)
    } else if format_tag == WAVE_FORMAT_EXTENSIBLE {
        let cb_size = base.cbSize;
        if cb_size < WAVE_FORMAT_EXTENSIBLE_EXTRA_SIZE {
            return Err(AudioError::UnsupportedFormat(format!(
                "WAVE_FORMAT_EXTENSIBLE cbSize too small: {cb_size} < {WAVE_FORMAT_EXTENSIBLE_EXTRA_SIZE}"
            )));
        }
        let ext = extensible.ok_or_else(|| {
            AudioError::UnsupportedFormat(
                "WAVE_FORMAT_EXTENSIBLE tag present without extensible struct".into(),
            )
        })?;
        // Copy unaligned fields safely from packed struct.
        let subformat = ext.SubFormat;
        let valid_bits = unsafe { ext.Samples.wValidBitsPerSample };
        let effective_valid = if valid_bits == 0 {
            bits_per_sample
        } else {
            valid_bits
        };

        if effective_valid > bits_per_sample {
            return Err(AudioError::UnsupportedFormat(format!(
                "wValidBitsPerSample ({effective_valid}) exceeds wBitsPerSample ({bits_per_sample})"
            )));
        }

        if subformat == SUBTYPE_IEEE_FLOAT {
            if bits_per_sample != 32 {
                return Err(AudioError::UnsupportedFormat(format!(
                    "EXTENSIBLE IEEE_FLOAT requires 32-bit container, got {bits_per_sample}"
                )));
            }
            (SampleFormat::F32, effective_valid)
        } else if subformat == SUBTYPE_PCM {
            let fmt = match bits_per_sample {
                16 => SampleFormat::I16,
                24 => SampleFormat::I24Packed,
                32 => SampleFormat::I32,
                other => {
                    return Err(AudioError::UnsupportedFormat(format!(
                        "unsupported EXTENSIBLE PCM container bit depth: {other}"
                    )));
                }
            };
            (fmt, effective_valid)
        } else {
            return Err(AudioError::UnsupportedFormat(format!(
                "unsupported EXTENSIBLE SubFormat GUID: {subformat:?}"
            )));
        }
    } else {
        return Err(AudioError::UnsupportedFormat(format!(
            "unsupported wFormatTag: 0x{format_tag:04X}"
        )));
    };

    Ok(ParsedWaveFormat {
        sample_rate,
        channels,
        block_align,
        bits_per_sample,
        valid_bits_per_sample,
        sample_format,
    })
}

/// Parses a WASAPI `WAVEFORMATEX*` pointer returned by `IAudioClient::GetMixFormat`.
///
/// # Safety
/// `ptr` must be a valid pointer returned by `IAudioClient::GetMixFormat`.
pub unsafe fn parse_wave_format_ptr(ptr: *const WAVEFORMATEX) -> Result<ParsedWaveFormat, AudioError> {
    if ptr.is_null() {
        return Err(AudioError::UnsupportedFormat("null WAVEFORMATEX pointer".into()));
    }
    let base = ptr.read_unaligned();
    let ext = if base.wFormatTag as u32 == WAVE_FORMAT_EXTENSIBLE
        && base.cbSize >= WAVE_FORMAT_EXTENSIBLE_EXTRA_SIZE
    {
        Some((ptr as *const WAVEFORMATEXTENSIBLE).read_unaligned())
    } else {
        None
    };
    parse_wave_format(&base, ext.as_ref())
}

/// Decodes raw interleaved WASAPI bytes into normalized `f32` samples (`[-1.0, 1.0]`).
///
/// When `is_silent` is `true` (`AUDCLNT_BUFFERFLAGS_SILENT`), ignores raw memory and outputs
/// exact `0.0` silence for `frame_count * channels` samples.
pub fn decode_pcm_to_f32(
    raw: &[u8],
    format: &ParsedWaveFormat,
    frame_count: usize,
    is_silent: bool,
) -> Result<Vec<f32>, AudioError> {
    let total_samples = frame_count
        .checked_mul(format.channels as usize)
        .ok_or_else(|| AudioError::UnsupportedFormat("sample count overflow".into()))?;

    if is_silent {
        return Ok(vec![0.0f32; total_samples]);
    }

    let required_bytes = frame_count
        .checked_mul(format.block_align as usize)
        .ok_or_else(|| AudioError::UnsupportedFormat("byte length overflow".into()))?;

    if raw.len() < required_bytes {
        return Err(AudioError::InvalidBufferLength {
            expected: required_bytes,
            actual: raw.len(),
        });
    }

    let bytes = &raw[..required_bytes];
    let mut out = Vec::with_capacity(total_samples);

    match format.sample_format {
        SampleFormat::F32 => {
            for &chunk in bytes.as_chunks::<4>().0 {
                let v = f32::from_le_bytes(chunk);
                out.push(if v.is_finite() { v } else { 0.0 });
            }
        }
        SampleFormat::I16 => {
            const SCALE: f32 = 1.0 / 32768.0;
            for &chunk in bytes.as_chunks::<2>().0 {
                let s = i16::from_le_bytes(chunk);
                out.push((s as f32 * SCALE).clamp(-1.0, 1.0));
            }
        }
        SampleFormat::I24Packed => {
            const SCALE: f32 = 1.0 / 8_388_608.0; // 2^23
            for &chunk in bytes.as_chunks::<3>().0 {
                // Sign-extend 24-bit little-endian signed integer into i32.
                let raw24 = (chunk[0] as u32) | ((chunk[1] as u32) << 8) | ((chunk[2] as u32) << 16);
                let signed = ((raw24 << 8) as i32) >> 8;
                out.push((signed as f32 * SCALE).clamp(-1.0, 1.0));
            }
        }
        SampleFormat::I32 => {
            // Both 32-bit PCM and 24-in-32 MSB-aligned WASAPI PCM scale cleanly by 2^31.
            const SCALE: f32 = 1.0 / 2_147_483_648.0; // 2^31
            for &chunk in bytes.as_chunks::<4>().0 {
                let s = i32::from_le_bytes(chunk);
                out.push((s as f32 * SCALE).clamp(-1.0, 1.0));
            }
        }
    }

    Ok(out)
}

/// Computes peak amplitude and RMS level in `[0.0, 1.0]` for normalized `f32` PCM samples.
pub fn compute_peak_and_rms(samples: &[f32]) -> (f32, f32) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut peak = 0.0f32;
    let mut sum_sq = 0.0f64;
    for &s in samples {
        let a = s.abs();
        if a > peak {
            peak = a;
        }
        sum_sq += (s as f64) * (s as f64);
    }
    let rms = (sum_sq / (samples.len() as f64)).sqrt() as f32;
    (peak.clamp(0.0, 1.0), rms.clamp(0.0, 1.0))
}

#[derive(Debug, Clone)]
pub struct AudioPcmChunk {
    pub qpc_100ns: i64,
    pub sample_rate: u32,
    pub channels: u16,
    pub frame_count: usize,
    pub is_silent: bool,
    pub peak_level: f32,
    pub rms_level: f32,
    /// Interleaved normalized `f32` PCM samples ready for encoding / metering.
    pub samples: Vec<f32>,
}

pub enum AudioReadOutcome {
    Packet(AudioPcmChunk),
    NoData,
    /// The audio endpoint was disconnected or changed (`AUDCLNT_E_DEVICE_INVALIDATED`).
    DeviceInvalidated,
    Error(AudioError),
}

#[derive(Debug, Clone)]
pub struct AudioEndpointInfo {
    pub id: String,
    pub friendly_name: String,
}

struct OwnedEventHandle(HANDLE);

impl Drop for OwnedEventHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct CoTaskMemWaveFormat(*mut WAVEFORMATEX);

impl Drop for CoTaskMemWaveFormat {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CoTaskMemFree(Some(self.0 as *const core::ffi::c_void));
            }
        }
    }
}

struct CaptureBufferReleaseGuard<'a> {
    client: &'a IAudioCaptureClient,
    frames: u32,
    released: bool,
}

impl<'a> CaptureBufferReleaseGuard<'a> {
    fn new(client: &'a IAudioCaptureClient, frames: u32) -> Self {
        Self {
            client,
            frames,
            released: false,
        }
    }

    fn release(mut self) -> Result<(), Win32Error> {
        self.released = true;
        unsafe { self.client.ReleaseBuffer(self.frames) }
            .map_err(|e| Win32Error::from_windows_err("IAudioCaptureClient::ReleaseBuffer", e))
    }
}

impl Drop for CaptureBufferReleaseGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            let _ = unsafe { self.client.ReleaseBuffer(self.frames) };
        }
    }
}

/// Silent shared-mode WASAPI render client kept alive on the loopback endpoint so Windows
/// audio engine continuously clocks loopback capture packets even on a silent desktop.
struct LoopbackSilenceGuard {
    render_client_audio: IAudioClient,
}

impl LoopbackSilenceGuard {
    fn start(device: &IMMDevice) -> Option<Self> {
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.ok()?;
        let mix_ptr = unsafe { client.GetMixFormat() }.ok()?;
        let _mix_guard = CoTaskMemWaveFormat(mix_ptr);

        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                DEFAULT_BUFFER_DURATION_100NS,
                0,
                mix_ptr,
                None,
            )
        }
        .ok()?;

        let frames = unsafe { client.GetBufferSize() }.ok()?;
        let render: IAudioRenderClient = unsafe { client.GetService() }.ok()?;
        if frames > 0 && unsafe { render.GetBuffer(frames) }.is_ok() {
            let _ = unsafe { render.ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) };
        }
        unsafe { client.Start() }.ok()?;
        Some(Self {
            render_client_audio: client,
        })
    }
}

impl Drop for LoopbackSilenceGuard {
    fn drop(&mut self) {
        let _ = unsafe { self.render_client_audio.Stop() };
    }
}

#[implement(IMMNotificationClient)]
struct DeviceChangeCallback {
    target_flow: EDataFlow,
    changed: Arc<AtomicBool>,
    signal_event_raw: isize,
}

impl DeviceChangeCallback {
    fn notify(&self) {
        self.changed.store(true, Ordering::Release);
        if self.signal_event_raw != 0 {
            let h = HANDLE(self.signal_event_raw as *mut core::ffi::c_void);
            unsafe {
                let _ = SetEvent(h);
            }
        }
    }
}

impl IMMNotificationClient_Impl for DeviceChangeCallback_Impl {
    fn OnDeviceStateChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _dwnewstate: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        self.notify();
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        self.notify();
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        _role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == self.target_flow {
            self.notify();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

/// RAII subscription to Windows Core Audio endpoint change notifications (`IMMNotificationClient`).
///
/// Signals a kernel Win32 event whenever the default audio endpoint changes or a USB headset/mic
/// is unplugged/replugged, enabling `< 300 ms` hot-swap recovery.
pub struct AudioDeviceNotifier {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
    changed: Arc<AtomicBool>,
    event: OwnedEventHandle,
}

impl AudioDeviceNotifier {
    pub fn register(kind: AudioSourceKind) -> Result<Self, AudioError> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(|e| {
                Win32Error::from_windows_err("CoCreateInstance(MMDeviceEnumerator)", e)
            })?;

        let ev_h = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|e| Win32Error::from_windows_err("CreateEventW(AudioHotSwap)", e))?;
        let event = OwnedEventHandle(ev_h);
        let changed = Arc::new(AtomicBool::new(false));
        let target_flow = match kind {
            AudioSourceKind::SystemLoopback => eRender,
            AudioSourceKind::Microphone => eCapture,
        };

        let callback: IMMNotificationClient = DeviceChangeCallback {
            target_flow,
            changed: Arc::clone(&changed),
            signal_event_raw: event.0 .0 as isize,
        }
        .into();

        unsafe { enumerator.RegisterEndpointNotificationCallback(&callback) }.map_err(|e| {
            Win32Error::from_windows_err("RegisterEndpointNotificationCallback", e)
        })?;

        Ok(Self {
            enumerator,
            client: callback,
            changed,
            event,
        })
    }

    pub fn event_handle(&self) -> HANDLE {
        self.event.0
    }

    pub fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::AcqRel)
    }
}

impl Drop for AudioDeviceNotifier {
    fn drop(&mut self) {
        let _ = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.client)
        };
    }
}

/// Active WASAPI capture client (system loopback or microphone) with event-driven wakeup,
/// loopback silence guard, and explicit device-invalidation handling.
///
/// Must live on the MTA thread that constructed it (`_com` is `!Send`).
pub struct WasapiCaptureClient {
    _com: ComGuard,
    source_kind: AudioSourceKind,
    device_id: Option<String>,
    audio_client: Option<IAudioClient>,
    capture_client: Option<IAudioCaptureClient>,
    silence_guard: Option<LoopbackSilenceGuard>,
    event_handle: Option<OwnedEventHandle>,
    format: ParsedWaveFormat,
    started: bool,
}

impl WasapiCaptureClient {
    /// Initializes and starts a WASAPI capture client on the current thread (initializes MTA
    /// safely via `ComGuard`).
    pub fn open(
        source_kind: AudioSourceKind,
        device_id: Option<String>,
    ) -> Result<Self, AudioError> {
        let com = ComGuard::attach_existing_or_mta()
            .map_err(|e| AudioError::Com(e.to_string()))?;

        let mut client = Self {
            _com: com,
            source_kind,
            device_id,
            audio_client: None,
            capture_client: None,
            silence_guard: None,
            event_handle: None,
            format: ParsedWaveFormat {
                sample_rate: 48_000,
                channels: 2,
                block_align: 8,
                bits_per_sample: 32,
                valid_bits_per_sample: 32,
                sample_format: SampleFormat::F32,
            },
            started: false,
        };
        client.reinit()?;
        Ok(client)
    }

    pub fn format(&self) -> ParsedWaveFormat {
        self.format
    }

    pub fn source_kind(&self) -> AudioSourceKind {
        self.source_kind
    }

    pub fn is_event_driven(&self) -> bool {
        self.event_handle.is_some()
    }

    /// Stops and drops the previous WASAPI client and initializes a fresh stream on the
    /// configured (or current default) audio endpoint.
    pub fn reinit(&mut self) -> Result<(), AudioError> {
        self.stop();
        self.silence_guard = None;
        self.capture_client = None;
        self.audio_client = None;
        self.event_handle = None;

        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .map_err(|e| Win32Error::from_windows_err("CoCreateInstance(MMDeviceEnumerator)", e))?;

        let device: IMMDevice = if let Some(ref id) = self.device_id {
            let id_w = to_wide_null(id);
            unsafe { enumerator.GetDevice(PCWSTR(id_w.as_ptr())) }
                .or_else(|_| default_endpoint(&enumerator, self.source_kind))
                .map_err(|e| Win32Error::from_windows_err("IMMDeviceEnumerator::GetDevice", e))?
        } else {
            default_endpoint(&enumerator, self.source_kind).map_err(|e| {
                Win32Error::from_windows_err("IMMDeviceEnumerator::GetDefaultAudioEndpoint", e)
            })?
        };

        let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| Win32Error::from_windows_err("IMMDevice::Activate(IAudioClient)", e))?;

        let mix_ptr = unsafe { audio_client.GetMixFormat() }
            .map_err(|e| Win32Error::from_windows_err("IAudioClient::GetMixFormat", e))?;
        let _mix_guard = CoTaskMemWaveFormat(mix_ptr);
        let parsed = unsafe { parse_wave_format_ptr(mix_ptr) }?;

        let base_flags = match self.source_kind {
            AudioSourceKind::SystemLoopback => AUDCLNT_STREAMFLAGS_LOOPBACK,
            AudioSourceKind::Microphone => 0,
        };

        // Prefer event-driven mode (`AUDCLNT_STREAMFLAGS_EVENTCALLBACK`), falling back to
        // timer-paced mode only if a specific loopback driver rejects EVENTCALLBACK.
        let mut event_handle_opt: Option<OwnedEventHandle> = None;
        let init_event_res = unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                base_flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                DEFAULT_BUFFER_DURATION_100NS,
                0,
                mix_ptr,
                None,
            )
        };

        if init_event_res.is_ok() {
            let ev = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
                .map_err(|e| Win32Error::from_windows_err("CreateEventW(WASAPI)", e))?;
            let owned_ev = OwnedEventHandle(ev);
            unsafe { audio_client.SetEventHandle(owned_ev.0) }
                .map_err(|e| Win32Error::from_windows_err("IAudioClient::SetEventHandle", e))?;
            event_handle_opt = Some(owned_ev);
        } else {
            unsafe {
                audio_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    base_flags,
                    DEFAULT_BUFFER_DURATION_100NS,
                    0,
                    mix_ptr,
                    None,
                )
            }
            .map_err(|e| Win32Error::from_windows_err("IAudioClient::Initialize", e))?;
        }

        let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService() }
            .map_err(|e| Win32Error::from_windows_err("IAudioClient::GetService(Capture)", e))?;

        unsafe { audio_client.Start() }
            .map_err(|e| Win32Error::from_windows_err("IAudioClient::Start", e))?;

        // For WASAPI Loopback, keep a silent render stream open on the exact same endpoint so
        // the Windows audio graph continuously delivers packets even when no app plays sound.
        let silence_guard = if self.source_kind == AudioSourceKind::SystemLoopback {
            LoopbackSilenceGuard::start(&device)
        } else {
            None
        };

        self.format = parsed;
        self.audio_client = Some(audio_client);
        self.capture_client = Some(capture_client);
        self.silence_guard = silence_guard;
        self.event_handle = event_handle_opt;
        self.started = true;
        Ok(())
    }

    /// Waits for either a new WASAPI audio buffer event, an endpoint hot-swap event, or `stop_event`.
    /// Returns `Ok(true)` if audio is ready, `Ok(false)` on timeout, stop signal, or device change.
    pub fn wait_for_data(
        &self,
        stop_event: Option<HANDLE>,
        timeout_ms: u32,
    ) -> Result<bool, AudioError> {
        self.wait_for_data_ex(stop_event, None, timeout_ms)
    }

    pub fn wait_for_data_ex(
        &self,
        stop_event: Option<HANDLE>,
        device_change_event: Option<HANDLE>,
        timeout_ms: u32,
    ) -> Result<bool, AudioError> {
        let Some(ref audio_ev) = self.event_handle else {
            return Ok(true);
        };

        let mut handles: Vec<HANDLE> = Vec::with_capacity(3);
        if let Some(stop) = stop_event {
            handles.push(stop);
        }
        if let Some(dev_ev) = device_change_event {
            handles.push(dev_ev);
        }
        let audio_idx = handles.len() as u32;
        handles.push(audio_ev.0);

        // SAFETY: `handles` contains valid kernel event handles.
        let wait_res = unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) };
        if wait_res == WAIT_TIMEOUT {
            Ok(false)
        } else if wait_res.0 == WAIT_OBJECT_0.0 + audio_idx {
            Ok(true)
        } else if wait_res.0 < WAIT_OBJECT_0.0 + audio_idx {
            Ok(false)
        } else {
            Err(AudioError::Win32(Win32Error::from_last_error(
                "WaitForMultipleObjects(WASAPI)",
            )))
        }
    }

    /// Reads and decodes the next available PCM packet from WASAPI, returning normalized `f32`
    /// samples along with its QPC timestamp (100-ns ticks) and peak/RMS meter levels.
    pub fn read_next_chunk(&self, clock: &QpcClock) -> AudioReadOutcome {
        let Some(ref capture) = self.capture_client else {
            return AudioReadOutcome::DeviceInvalidated;
        };

        let next_frames = match unsafe { capture.GetNextPacketSize() } {
            Ok(n) => n,
            Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                return AudioReadOutcome::DeviceInvalidated;
            }
            Err(e) => {
                return AudioReadOutcome::Error(AudioError::Win32(Win32Error::from_windows_err(
                    "IAudioCaptureClient::GetNextPacketSize",
                    e,
                )));
            }
        };

        if next_frames == 0 {
            return AudioReadOutcome::NoData;
        }

        let mut data_ptr: *mut u8 = std::ptr::null_mut();
        let mut frames_to_read: u32 = 0;
        let mut flags: u32 = 0;
        let mut qpc_pos: u64 = 0;

        let get_res = unsafe {
            capture.GetBuffer(
                &mut data_ptr,
                &mut frames_to_read,
                &mut flags,
                None,
                Some(&mut qpc_pos),
            )
        };
        if let Err(e) = get_res {
            if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                return AudioReadOutcome::DeviceInvalidated;
            }
            return AudioReadOutcome::Error(AudioError::Win32(Win32Error::from_windows_err(
                "IAudioCaptureClient::GetBuffer",
                e,
            )));
        }

        // Guard ensures ReleaseBuffer is ALWAYS called even if decode fails.
        let release_guard = CaptureBufferReleaseGuard::new(capture, frames_to_read);

        let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
        let frame_count = frames_to_read as usize;
        let byte_len = frame_count.saturating_mul(self.format.block_align as usize);

        let raw_slice: &[u8] = if is_silent || byte_len == 0 {
            &[]
        } else {
            // SAFETY: WASAPI guarantees `data_ptr` is valid for `frames_to_read * block_align`
            // bytes until `ReleaseBuffer` is invoked.
            unsafe { std::slice::from_raw_parts(data_ptr, byte_len) }
        };

        let samples = match decode_pcm_to_f32(raw_slice, &self.format, frame_count, is_silent) {
            Ok(s) => s,
            Err(err) => {
                drop(release_guard);
                return AudioReadOutcome::Error(err);
            }
        };

        if let Err(err) = release_guard.release() {
            if err.code == AUDCLNT_E_DEVICE_INVALIDATED.0 {
                return AudioReadOutcome::DeviceInvalidated;
            }
            return AudioReadOutcome::Error(AudioError::Win32(err));
        }

        let (peak_level, rms_level) = compute_peak_and_rms(&samples);
        let qpc_100ns = if qpc_pos > 0 {
            clock
                .convert_u64_qpc_to_100ns(qpc_pos)
                .unwrap_or_else(|| clock.now_100ns())
        } else {
            clock.now_100ns()
        };

        AudioReadOutcome::Packet(AudioPcmChunk {
            qpc_100ns,
            sample_rate: self.format.sample_rate,
            channels: self.format.channels,
            frame_count,
            is_silent,
            peak_level,
            rms_level,
            samples,
        })
    }

    pub fn stop(&mut self) {
        if self.started {
            if let Some(ref client) = self.audio_client {
                let _ = unsafe { client.Stop() };
            }
            self.started = false;
        }
    }
}

impl Drop for WasapiCaptureClient {
    fn drop(&mut self) {
        self.stop();
    }
}

fn default_endpoint(
    enumerator: &IMMDeviceEnumerator,
    kind: AudioSourceKind,
) -> windows::core::Result<IMMDevice> {
    let data_flow = match kind {
        AudioSourceKind::SystemLoopback => eRender,
        AudioSourceKind::Microphone => eCapture,
    };
    unsafe { enumerator.GetDefaultAudioEndpoint(data_flow, eConsole) }
}

/// Enumerates active Windows audio endpoints for UI selection (`SystemLoopback` -> render devices,
/// `Microphone` -> capture devices).
pub fn list_audio_endpoints(kind: AudioSourceKind) -> Result<Vec<AudioEndpointInfo>, AudioError> {
    let _com = ComGuard::attach_existing_or_mta()
        .map_err(|e| AudioError::Com(e.to_string()))?;

    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| Win32Error::from_windows_err("CoCreateInstance(MMDeviceEnumerator)", e))?;

    let data_flow = match kind {
        AudioSourceKind::SystemLoopback => eRender,
        AudioSourceKind::Microphone => eCapture,
    };

    let collection = unsafe { enumerator.EnumAudioEndpoints(data_flow, DEVICE_STATE_ACTIVE) }
        .map_err(|e| Win32Error::from_windows_err("EnumAudioEndpoints", e))?;
    let count = unsafe { collection.GetCount() }
        .map_err(|e| Win32Error::from_windows_err("IMMDeviceCollection::GetCount", e))?;

    let mut out = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let Ok(dev) = (unsafe { collection.Item(idx) }) else {
            continue;
        };
        let Ok(id_pwstr) = (unsafe { dev.GetId() }) else {
            continue;
        };
        let id = unsafe { id_pwstr.to_string() }.unwrap_or_default();
        unsafe {
            CoTaskMemFree(Some(id_pwstr.0 as *const core::ffi::c_void));
        }

        let friendly_name = unsafe { dev.OpenPropertyStore(STGM_READ) }
            .ok()
            .and_then(|store| {
                let mut prop = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.ok()?;
                let name = prop.to_string();
                let _ = unsafe { PropVariantClear(&mut prop) };
                Some(name)
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.clone());

        out.push(AudioEndpointInfo { id, friendly_name });
    }

    Ok(out)
}

#[derive(Debug, Clone, Default)]
pub struct AudioMeterSnapshot {
    pub system_peak: f32,
    pub system_rms: f32,
    pub mic_peak: f32,
    pub mic_rms: f32,
    pub system_status: String,
    pub mic_status: String,
}

struct SharedMeterChannel {
    peak_bits: AtomicU32,
    rms_bits: AtomicU32,
    status: Mutex<String>,
}

impl SharedMeterChannel {
    fn new(initial: &str) -> Self {
        Self {
            peak_bits: AtomicU32::new(0),
            rms_bits: AtomicU32::new(0),
            status: Mutex::new(initial.to_string()),
        }
    }

    fn store_levels(&self, peak: f32, rms: f32) {
        self.peak_bits.store(peak.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        self.rms_bits.store(rms.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    fn decay_towards_zero(&self) {
        let cur_p = f32::from_bits(self.peak_bits.load(Ordering::Relaxed));
        let cur_r = f32::from_bits(self.rms_bits.load(Ordering::Relaxed));
        self.store_levels(cur_p * 0.72, cur_r * 0.72);
    }

    fn load_levels(&self) -> (f32, f32) {
        (
            f32::from_bits(self.peak_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.rms_bits.load(Ordering::Relaxed)),
        )
    }

    fn set_status(&self, s: impl Into<String>) {
        *self.status.lock() = s.into();
    }

    fn status(&self) -> String {
        self.status.lock().clone()
    }
}

struct MeterControl {
    stop_flag: AtomicBool,
    active_flag: AtomicBool,
    wake_event: isize,
    stop_event: isize,
}

impl Drop for MeterControl {
    fn drop(&mut self) {
        for raw in [self.wake_event, self.stop_event] {
            if raw != 0 {
                unsafe {
                    let _ = CloseHandle(HANDLE(raw as *mut core::ffi::c_void));
                }
            }
        }
    }
}

/// Dual-channel live audio level monitor (System loopback + Microphone) for the overlay top bar.
///
/// Sleeps on a Win32 event (`0% CPU`) whenever `set_active(false)` is set (i.e. overlay hidden),
/// and wakes immediately when the overlay becomes visible. Handles `AUDCLNT_E_DEVICE_INVALIDATED`
/// cleanly with automatic reinit.
pub struct AudioMeterMonitor {
    control: Arc<MeterControl>,
    sys_channel: Arc<SharedMeterChannel>,
    mic_channel: Arc<SharedMeterChannel>,
    threads: Vec<JoinHandle<()>>,
}

impl AudioMeterMonitor {
    pub fn start(
        system_device_id: Option<String>,
        mic_device_id: Option<String>,
        clock: QpcClock,
    ) -> Result<Self, AudioError> {
        // Manual-reset wake event (signaled while overlay is visible) and stop event.
        let wake_h = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|e| Win32Error::from_windows_err("CreateEventW(AudioMeterWake)", e))?;
        let stop_h = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(h) => h,
            Err(e) => {
                unsafe {
                    let _ = CloseHandle(wake_h);
                }
                return Err(Win32Error::from_windows_err("CreateEventW(AudioMeterStop)", e).into());
            }
        };

        let control = Arc::new(MeterControl {
            stop_flag: AtomicBool::new(false),
            active_flag: AtomicBool::new(false),
            wake_event: wake_h.0 as isize,
            stop_event: stop_h.0 as isize,
        });

        let sys_channel = Arc::new(SharedMeterChannel::new("Ожидание"));
        let mic_channel = Arc::new(SharedMeterChannel::new("Ожидание"));

        let mut threads = Vec::with_capacity(2);
        {
            let ctrl = Arc::clone(&control);
            let ch = Arc::clone(&sys_channel);
            let h = thread::Builder::new()
                .name("shadowrs-meter-sys".into())
                .spawn(move || {
                    meter_worker_loop(AudioSourceKind::SystemLoopback, system_device_id, clock, ctrl, ch);
                })
                .map_err(|e| AudioError::Com(format!("spawn system meter thread failed: {e}")))?;
            threads.push(h);
        }
        {
            let ctrl = Arc::clone(&control);
            let ch = Arc::clone(&mic_channel);
            let h = thread::Builder::new()
                .name("shadowrs-meter-mic".into())
                .spawn(move || {
                    meter_worker_loop(AudioSourceKind::Microphone, mic_device_id, clock, ctrl, ch);
                })
                .map_err(|e| AudioError::Com(format!("spawn mic meter thread failed: {e}")))?;
            threads.push(h);
        }

        Ok(Self {
            control,
            sys_channel,
            mic_channel,
            threads,
        })
    }

    /// Toggles active metering. When `false`, both worker threads drop WASAPI clients and sleep
    /// in kernel wait (`0% CPU`) until `set_active(true)` is called.
    pub fn set_active(&self, active: bool) {
        self.control.active_flag.store(active, Ordering::Release);
        let wake = HANDLE(self.control.wake_event as *mut core::ffi::c_void);
        unsafe {
            if active {
                let _ = SetEvent(wake);
            } else {
                let _ = ResetEvent(wake);
            }
        }
        if !active {
            self.sys_channel.store_levels(0.0, 0.0);
            self.mic_channel.store_levels(0.0, 0.0);
        }
    }

    pub fn snapshot(&self) -> AudioMeterSnapshot {
        let (system_peak, system_rms) = self.sys_channel.load_levels();
        let (mic_peak, mic_rms) = self.mic_channel.load_levels();
        AudioMeterSnapshot {
            system_peak,
            system_rms,
            mic_peak,
            mic_rms,
            system_status: self.sys_channel.status(),
            mic_status: self.mic_channel.status(),
        }
    }

    pub fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.control.stop_flag.store(true, Ordering::Release);
        let stop = HANDLE(self.control.stop_event as *mut core::ffi::c_void);
        let wake = HANDLE(self.control.wake_event as *mut core::ffi::c_void);
        unsafe {
            let _ = SetEvent(stop);
            let _ = SetEvent(wake);
        }
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioMeterMonitor {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

fn meter_worker_loop(
    kind: AudioSourceKind,
    device_id: Option<String>,
    clock: QpcClock,
    control: Arc<MeterControl>,
    channel: Arc<SharedMeterChannel>,
) {
    let wake_handle = HANDLE(control.wake_event as *mut core::ffi::c_void);
    let stop_handle = HANDLE(control.stop_event as *mut core::ffi::c_void);
    let wait_handles = [stop_handle, wake_handle];

    let mut client: Option<WasapiCaptureClient> = None;

    while !control.stop_flag.load(Ordering::Acquire) {
        if !control.active_flag.load(Ordering::Acquire) {
            // Release WASAPI stream while hidden so zero audio buffers or CPU cycles are used.
            client = None;
            channel.set_status("Скрыт");
            let _ = unsafe { WaitForMultipleObjects(&wait_handles, false, INFINITE) };
            continue;
        }

        if client.is_none() {
            match WasapiCaptureClient::open(kind, device_id.clone()) {
                Ok(c) => {
                    channel.set_status(format!(
                        "Активен ({} Гц, {} к.)",
                        c.format().sample_rate,
                        c.format().channels
                    ));
                    client = Some(c);
                }
                Err(err) => {
                    channel.set_status(format!("Нет устройства: {err}"));
                    channel.store_levels(0.0, 0.0);
                    let res = unsafe { WaitForSingleObject(stop_handle, 1000) };
                    if res == WAIT_OBJECT_0 {
                        break;
                    }
                    continue;
                }
            }
        }

        let Some(ref active_client) = client else {
            continue;
        };

        if active_client.is_event_driven() {
            let _ = active_client.wait_for_data(Some(stop_handle), 40);
        } else {
            let res = unsafe { WaitForSingleObject(stop_handle, 20) };
            if res == WAIT_OBJECT_0 {
                break;
            }
        }

        let mut saw_packet = false;
        let mut needs_reinit = false;
        let mut max_peak = 0.0f32;
        let mut max_rms = 0.0f32;

        loop {
            match active_client.read_next_chunk(&clock) {
                AudioReadOutcome::Packet(chunk) => {
                    saw_packet = true;
                    if chunk.peak_level > max_peak {
                        max_peak = chunk.peak_level;
                    }
                    if chunk.rms_level > max_rms {
                        max_rms = chunk.rms_level;
                    }
                }
                AudioReadOutcome::NoData => break,
                AudioReadOutcome::DeviceInvalidated => {
                    channel.set_status("Переподключение...");
                    needs_reinit = true;
                    break;
                }
                AudioReadOutcome::Error(err) => {
                    channel.set_status(format!("Ошибка: {err}"));
                    needs_reinit = true;
                    break;
                }
            }
        }

        if saw_packet {
            channel.store_levels(max_peak, max_rms);
        } else {
            channel.decay_towards_zero();
        }

        if needs_reinit {
            client = None;
            channel.store_levels(0.0, 0.0);
            thread::sleep(Duration::from_millis(150));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE_0;

    fn make_base_wfx(tag: u16, channels: u16, rate: u32, bits: u16, cb_size: u16) -> WAVEFORMATEX {
        let block_align = channels * (bits / 8);
        WAVEFORMATEX {
            wFormatTag: tag,
            nChannels: channels,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * block_align as u32,
            nBlockAlign: block_align,
            wBitsPerSample: bits,
            cbSize: cb_size,
        }
    }

    #[test]
    fn distinguishes_32bit_int_pcm_from_32bit_ieee_float() {
        // 32-bit PCM must decode as I32, NEVER blindly cast to F32!
        let pcm32 = make_base_wfx(WAVE_FORMAT_PCM as u16, 2, 48_000, 32, 0);
        let parsed = parse_wave_format(&pcm32, None).expect("PCM 32-bit should parse");
        assert_eq!(parsed.sample_format, SampleFormat::I32);

        let float32 = make_base_wfx(WAVE_FORMAT_IEEE_FLOAT as u16, 2, 48_000, 32, 0);
        let parsed_f = parse_wave_format(&float32, None).expect("IEEE float 32-bit should parse");
        assert_eq!(parsed_f.sample_format, SampleFormat::F32);
    }

    #[test]
    fn parses_waveformatextensible_float_and_24in32_pcm() {
        let base = make_base_wfx(WAVE_FORMAT_EXTENSIBLE as u16, 2, 48_000, 32, 22);
        let ext_float = WAVEFORMATEXTENSIBLE {
            Format: base,
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 32,
            },
            dwChannelMask: 3,
            SubFormat: SUBTYPE_IEEE_FLOAT,
        };
        let p_float = parse_wave_format(&base, Some(&ext_float)).unwrap();
        assert_eq!(p_float.sample_format, SampleFormat::F32);
        assert_eq!(p_float.valid_bits_per_sample, 32);

        let ext_24in32 = WAVEFORMATEXTENSIBLE {
            Format: base,
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 24,
            },
            dwChannelMask: 3,
            SubFormat: SUBTYPE_PCM,
        };
        let p_24in32 = parse_wave_format(&base, Some(&ext_24in32)).unwrap();
        assert_eq!(p_24in32.sample_format, SampleFormat::I32);
        assert_eq!(p_24in32.valid_bits_per_sample, 24);

        // Truncated extensible header must fail cleanly.
        let bad_base = make_base_wfx(WAVE_FORMAT_EXTENSIBLE as u16, 2, 48_000, 32, 8);
        assert!(parse_wave_format(&bad_base, Some(&ext_float)).is_err());

        // Unknown subformat GUID must fail cleanly.
        let bad_guid = WAVEFORMATEXTENSIBLE {
            Format: base,
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 32,
            },
            dwChannelMask: 3,
            SubFormat: GUID::from_u128(0xDEAD_BEEF),
        };
        assert!(parse_wave_format(&base, Some(&bad_guid)).is_err());
    }

    #[test]
    fn decodes_all_supported_pcm_formats_and_silence() {
        // 16-bit PCM: [0, 16384, -32768] -> [0.0, 0.5, -1.0]
        let fmt16 = ParsedWaveFormat {
            sample_rate: 48_000,
            channels: 1,
            block_align: 2,
            bits_per_sample: 16,
            valid_bits_per_sample: 16,
            sample_format: SampleFormat::I16,
        };
        let mut bytes16 = Vec::new();
        bytes16.extend_from_slice(&0i16.to_le_bytes());
        bytes16.extend_from_slice(&16384i16.to_le_bytes());
        bytes16.extend_from_slice(&i16::MIN.to_le_bytes());
        let s16 = decode_pcm_to_f32(&bytes16, &fmt16, 3, false).unwrap();
        assert!((s16[0] - 0.0).abs() < 1e-6);
        assert!((s16[1] - 0.5).abs() < 1e-5);
        assert!((s16[2] - (-1.0)).abs() < 1e-6);

        // 24-bit packed PCM: +0x400000 (+0.5) and -0x800000 (-1.0)
        let fmt24 = ParsedWaveFormat {
            sample_rate: 48_000,
            channels: 1,
            block_align: 3,
            bits_per_sample: 24,
            valid_bits_per_sample: 24,
            sample_format: SampleFormat::I24Packed,
        };
        let bytes24 = [0x00, 0x00, 0x40, 0x00, 0x00, 0x80];
        let s24 = decode_pcm_to_f32(&bytes24, &fmt24, 2, false).unwrap();
        assert!((s24[0] - 0.5).abs() < 1e-6);
        assert!((s24[1] - (-1.0)).abs() < 1e-6);

        // 32-bit int PCM: +0x4000_0000 (+0.5) and i32::MIN (-1.0)
        let fmt32 = ParsedWaveFormat {
            sample_rate: 48_000,
            channels: 1,
            block_align: 4,
            bits_per_sample: 32,
            valid_bits_per_sample: 24,
            sample_format: SampleFormat::I32,
        };
        let mut bytes32 = Vec::new();
        bytes32.extend_from_slice(&0x4000_0000_i32.to_le_bytes());
        bytes32.extend_from_slice(&i32::MIN.to_le_bytes());
        let s32 = decode_pcm_to_f32(&bytes32, &fmt32, 2, false).unwrap();
        assert!((s32[0] - 0.5).abs() < 1e-6);
        assert!((s32[1] - (-1.0)).abs() < 1e-6);

        // Silence flag must emit exact zeros regardless of raw bytes.
        let silent = decode_pcm_to_f32(&[], &fmt32, 4, true).unwrap();
        assert_eq!(silent, vec![0.0, 0.0, 0.0, 0.0]);
        assert_eq!(compute_peak_and_rms(&silent), (0.0, 0.0));

        // Peak & RMS on [0.5, -1.0]
        let (peak, rms) = compute_peak_and_rms(&s32);
        assert!((peak - 1.0).abs() < 1e-6);
        assert!((rms - ((0.25f32 + 1.0) / 2.0).sqrt()).abs() < 1e-5);
    }
}

//! Instant Replay Engine Coordinator:
//! - State machine: `Stopped -> Starting -> Armed -> ProtectedContent / Recovering`
//! - Dedicated MTA video capture + encode worker (WGC primary -> DXGI fallback, D3D11 Video
//!   Processor BGRA->NV12 / HDR10 P010 in VRAM, direct NVENC `MaxFps` -> MF HW MFT fallback)
//! - Automatic optimal bitrate (`compute_auto_bitrate_kbps`) & automatic RAM sizing
//! - Simple zero-duplication multi-track audio model:
//!   * Case A (`split_audio_apps.is_empty()`): single WASAPI `SystemLoopback` ("Основной звук") + Mic
//!   * Case B (`!split_audio_apps.is_empty()`): checked apps -> dedicated Process Loopback + AAC tracks;
//!     all unchecked active apps -> software-mixed (`f32` sum + soft clipping) into a single
//!     `"Основной звук"` AAC track + separate `"Микрофон"` track.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::Local;
use crossbeam_channel::{bounded, Receiver, Sender};
use parking_lot::Mutex;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::System::Threading::{
    CreateEventW, CreateWaitableTimerExW, SetEvent, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::capture::app_audio::{
    enumerate_audio_apps, ProcessLoopbackCapture, MAX_APP_AUDIO_TRACKS,
};
use crate::capture::audio::{
    AudioDeviceNotifier, AudioReadOutcome, AudioSourceKind, WasapiCaptureClient,
};
use crate::capture::dxgi::{AcquireOutcome, DxgiDuplicator};
use crate::capture::screenshot::{
    capture_desktop_screenshot_on_demand, save_gpu_texture_as_png, ScreenshotResult,
};
use crate::capture::wgc::{WgcMonitorCapture, WgcPollOutcome};
use crate::capture::{
    create_shared_d3d11_device, resolve_monitor, BoundedDropOldestQueue, CaptureState,
    CapturedGpuFrame, GPU_FRAME_RING_CAPACITY,
};
use crate::clips::generate_unique_clip_path;
use crate::clock::{secs_to_ticks_100ns, QpcClock, TICKS_PER_SECOND};
use crate::config::{
    compute_auto_bitrate_kbps, compute_auto_replay_ram_mb, Config, HdrMode, NvencProfile,
    RecordResolution, VideoCodec, MAX_FPS, MIN_FPS,
};
use crate::encode::d3d_convert::D3D11VideoConverter;
use crate::encode::mf_audio::{
    AudioResampler48k, MfAacEncoder, AAC_FRAME_SAMPLES, TARGET_SAMPLE_RATE,
};
use crate::encode::mp4_mux::{write_snapshot_mp4, MuxResult, StreamingMp4Writer};
use crate::encode::{create_video_encoder, EncoderError, VideoEncoder, VideoEncoderParams};
use crate::logging::Subsystem;
use crate::platform::com::ComGuard;
use crate::platform::win32::get_game_info_for_hwnd;
use crate::ring_buffer::{MediaPacket, SharedReplayRingBuffer, TrackKind};

/// Win32 wakeup message posted to the UI owner HWND when an async engine event arrives.
pub const WM_ENGINE_WAKE: u32 = WM_APP + 103;

/// Number of interleaved stereo `f32` samples per 1024-frame AAC-LC mixer tick.
const MIX_TICK_SAMPLES: usize = AAC_FRAME_SAMPLES * 2;
/// Hard per-source PCM queue ceiling (~170 ms at 48 kHz stereo) to cap latency and RAM.
const MIX_SOURCE_MAX_SAMPLES: usize = MIX_TICK_SAMPLES * 8;
/// Target trim depth when a source drifts ahead (~42 ms at 48 kHz stereo).
const MIX_SOURCE_TRIM_TARGET: usize = MIX_TICK_SAMPLES * 2;

#[derive(Debug, Clone)]
pub struct EngineHealth {
    pub state: CaptureState,
    pub capture_backend: String,
    pub encoder_backend: String,
    pub active_codec: VideoCodec,
    pub is_hdr10: bool,
    pub monitor_label: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub actual_fps: f32,
    pub encode_frame_ms: f32,
    pub buffered_bytes: usize,
    pub max_bytes: usize,
    pub buffered_secs: f32,
    pub manual_recording: bool,
    pub manual_recording_secs: f32,
    pub frames_encoded: u64,
    pub frames_dropped: u64,
    pub system_audio_status: String,
    pub mic_audio_status: String,
    pub system_audio_packets: u64,
    pub mic_audio_packets: u64,
    /// Names of applications currently being recorded into dedicated per-app MP4 audio tracks.
    pub active_app_audio_tracks: Vec<String>,
    pub last_error: Option<String>,
}

impl Default for EngineHealth {
    fn default() -> Self {
        Self {
            state: CaptureState::Stopped,
            capture_backend: "Не запущен".into(),
            encoder_backend: "Не запущен".into(),
            active_codec: VideoCodec::Av1,
            is_hdr10: false,
            monitor_label: "Основной монитор".into(),
            width: 0,
            height: 0,
            fps: 60,
            actual_fps: 0.0,
            encode_frame_ms: 0.0,
            buffered_bytes: 0,
            max_bytes: 0,
            buffered_secs: 0.0,
            manual_recording: false,
            manual_recording_secs: 0.0,
            frames_encoded: 0,
            frames_dropped: 0,
            system_audio_status: "Остановлен".into(),
            mic_audio_status: "Остановлен".into(),
            system_audio_packets: 0,
            mic_audio_packets: 0,
            active_app_audio_tracks: Vec::new(),
            last_error: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum EngineEvent {
    StateChanged(CaptureState),
    ReplaySaved {
        path: PathBuf,
        duration_ms: u64,
        save_elapsed_ms: u64,
        total_bytes: u64,
        codec: VideoCodec,
    },
    ReplaySaveFailed(String),
    ManualRecordingStarted {
        path: PathBuf,
    },
    ManualRecordingSaved {
        path: PathBuf,
        duration_ms: u64,
        total_bytes: u64,
        codec: VideoCodec,
    },
    ManualRecordingFailed(String),
    ScreenshotSaved {
        path: PathBuf,
        width: u32,
        height: u32,
        total_bytes: u64,
        was_hdr: bool,
    },
    ScreenshotFailed(String),
}

struct ScreenshotRequest {
    output_path: PathBuf,
    reply_tx: Option<Sender<Result<ScreenshotResult, String>>>,
}

struct SaveReplayJob {
    duration_secs: u32,
    output_dir: PathBuf,
    sort_by_game_folder: bool,
    game_label: Option<String>,
    explicit_output_path: Option<PathBuf>,
    reply_tx: Option<Sender<Result<MuxResult, String>>>,
}

#[derive(Debug, Clone)]
pub struct CaptureProfile {
    pub codec: VideoCodec,
    pub record_resolution: RecordResolution,
    pub hdr_mode: HdrMode,
    pub fps: u32,
    pub replay_duration_secs: u32,
    pub cfr_pacing: bool,
    pub monitor_device_name: Option<String>,
    pub system_audio_device_id: Option<String>,
    pub mic_audio_device_id: Option<String>,
    pub split_audio_apps: Vec<String>,
}

impl From<&Config> for CaptureProfile {
    fn from(cfg: &Config) -> Self {
        Self {
            codec: cfg.codec,
            record_resolution: cfg.record_resolution,
            hdr_mode: HdrMode::Auto,
            fps: cfg.fps,
            replay_duration_secs: cfg.replay_duration_secs,
            cfr_pacing: cfg.cfr_pacing,
            monitor_device_name: cfg.monitor_device_name.clone(),
            system_audio_device_id: cfg.system_audio_device_id.clone(),
            mic_audio_device_id: cfg.mic_audio_device_id.clone(),
            split_audio_apps: cfg.split_audio_apps.clone(),
        }
    }
}

fn resolve_auto_ram_bytes(config: &Config) -> usize {
    let (src_w, src_h) = resolve_monitor(config.monitor_device_name.as_deref())
        .map(|m| (m.width, m.height))
        .unwrap_or((1920, 1080));
    let (out_w, out_h) = config.record_resolution.resolve_dimensions(src_w, src_h);
    let mb = compute_auto_replay_ram_mb(
        out_w,
        out_h,
        config.fps,
        config.codec,
        config.replay_duration_secs,
    );
    (mb as usize) * 1024 * 1024
}

struct AudioStopSignal {
    stop_flag: AtomicBool,
    stop_event_raw: isize,
}

impl AudioStopSignal {
    fn new() -> Self {
        let raw = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map(|h| h.0 as isize)
            .unwrap_or(0);
        Self {
            stop_flag: AtomicBool::new(false),
            stop_event_raw: raw,
        }
    }

    fn signal(&self) {
        self.stop_flag.store(true, Ordering::Release);
        if self.stop_event_raw != 0 {
            let h = HANDLE(self.stop_event_raw as *mut core::ffi::c_void);
            unsafe {
                let _ = SetEvent(h);
            }
        }
    }

    fn event_handle(&self) -> Option<HANDLE> {
        if self.stop_event_raw != 0 {
            Some(HANDLE(self.stop_event_raw as *mut core::ffi::c_void))
        } else {
            None
        }
    }
}

impl Drop for AudioStopSignal {
    fn drop(&mut self) {
        if self.stop_event_raw != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.stop_event_raw as *mut core::ffi::c_void));
            }
            self.stop_event_raw = 0;
        }
    }
}

struct LiveAudioControls {
    mic_muted: AtomicBool,
    split_apps: Mutex<Vec<String>>,
}

impl LiveAudioControls {
    fn from_config(cfg: &Config) -> Self {
        Self {
            mic_muted: AtomicBool::new(cfg.mic_muted),
            split_apps: Mutex::new(cfg.split_audio_apps.clone()),
        }
    }

    fn is_mic_muted(&self) -> bool {
        self.mic_muted.load(Ordering::Acquire)
    }

    fn is_split_app(&self, exe_key: &str) -> bool {
        self.split_apps.lock().iter().any(|k| k == exe_key)
    }
}

/// Smooth soft-clipper for summed `f32` audio:
/// - Transparent (`x`) for `|x| <= 0.85`
/// - C¹-continuous `tanh` knee approaching `±1.0` above `0.85` (zero harsh digital clipping)
/// - Maps non-finite values to `0.0`.
#[inline]
pub fn soft_clip_f32(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    const THRESHOLD: f32 = 0.85;
    const HEADROOM: f32 = 1.0 - THRESHOLD;
    let ax = x.abs();
    if ax <= THRESHOLD {
        x
    } else {
        let over = (ax - THRESHOLD) / HEADROOM;
        let shaped = THRESHOLD + HEADROOM * over.tanh();
        shaped.copysign(x)
    }
}

/// Sums arbitrary 48 kHz stereo `f32` app buffers with smooth soft clipping into interleaved `i16`.
pub fn mix_f32_streams_soft_clip_to_i16(streams: &[&[f32]], out_samples: usize) -> Vec<i16> {
    let mut sum = vec![0.0f32; out_samples];
    for stream in streams {
        let n = stream.len().min(out_samples);
        for (dst, &src) in sum[..n].iter_mut().zip(&stream[..n]) {
            if src.is_finite() {
                *dst += src;
            }
        }
    }
    let mut out = Vec::with_capacity(out_samples);
    for s in sum {
        let clipped = soft_clip_f32(s);
        let sample_i16 = (clipped * 32767.0)
            .round()
            .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        out.push(sample_i16);
    }
    out
}

/// Manages the background Instant Replay capture/encode pipeline (Video + Audio)
/// and the async MP4 save worker.
pub struct ReplayEngine {
    clock: QpcClock,
    ring_buffer: SharedReplayRingBuffer,
    live_replay_duration_secs: Arc<AtomicU32>,
    health: Arc<Mutex<EngineHealth>>,
    audio_controls: Arc<LiveAudioControls>,
    manual_rec: Arc<Mutex<Option<StreamingMp4Writer>>>,
    force_idr_req: Arc<AtomicBool>,
    screenshot_req: Arc<Mutex<Option<ScreenshotRequest>>>,
    event_tx: Sender<EngineEvent>,
    event_rx: Receiver<EngineEvent>,
    wake_hwnd_raw: isize,
    save_tx: Option<Sender<SaveReplayJob>>,
    save_handle: Option<JoinHandle<()>>,
    capture_stop: Option<Arc<AtomicBool>>,
    capture_handle: Option<JoinHandle<()>>,
    audio_stop: Option<Arc<AudioStopSignal>>,
    audio_handles: Vec<JoinHandle<()>>,
    active_profile: Option<CaptureProfile>,
    replay_user_enabled: bool,
    manual_started_capture: bool,
}

impl ReplayEngine {
    pub fn new(config: &Config, clock: QpcClock, wake_hwnd: Option<HWND>) -> Self {
        let max_dur_100ns =
            secs_to_ticks_100ns(config.replay_duration_secs as u64).unwrap_or(120 * TICKS_PER_SECOND);
        let max_bytes = resolve_auto_ram_bytes(config);
        let ring_buffer = SharedReplayRingBuffer::new(max_dur_100ns, max_bytes);

        let health = Arc::new(Mutex::new(EngineHealth {
            max_bytes,
            fps: config.fps,
            active_codec: config.codec,
            ..EngineHealth::default()
        }));

        let (event_tx, event_rx) = bounded(32);
        let (save_tx, save_rx) = bounded::<SaveReplayJob>(8);
        let wake_hwnd_raw = wake_hwnd.map_or(0, |h| h.0 as isize);

        let rb_for_save = ring_buffer.clone();
        let ev_tx_for_save = event_tx.clone();
        let save_handle = thread::Builder::new()
            .name("shadowrs-mp4-io".into())
            .spawn(move || save_worker_loop(save_rx, rb_for_save, ev_tx_for_save, wake_hwnd_raw))
            .ok();

        let audio_controls = Arc::new(LiveAudioControls::from_config(config));

        Self {
            clock,
            ring_buffer,
            live_replay_duration_secs: Arc::new(AtomicU32::new(config.replay_duration_secs)),
            health,
            audio_controls,
            manual_rec: Arc::new(Mutex::new(None)),
            force_idr_req: Arc::new(AtomicBool::new(false)),
            screenshot_req: Arc::new(Mutex::new(None)),
            event_tx,
            event_rx,
            wake_hwnd_raw,
            save_tx: Some(save_tx),
            save_handle,
            capture_stop: None,
            capture_handle: None,
            audio_stop: None,
            audio_handles: Vec::new(),
            active_profile: None,
            replay_user_enabled: false,
            manual_started_capture: false,
        }
    }

    /// Returns `true` when Instant Replay was explicitly turned ON by the user.
    pub fn is_replay_enabled(&self) -> bool {
        self.replay_user_enabled && self.capture_handle.is_some()
    }

    pub fn set_mic_muted(&self, muted: bool) {
        self.audio_controls.mic_muted.store(muted, Ordering::Release);
    }

    pub fn is_running(&self) -> bool {
        self.capture_handle.is_some()
    }

    pub fn is_manual_recording(&self) -> bool {
        self.manual_rec.lock().is_some()
    }

    pub fn health(&self) -> EngineHealth {
        let stats = self.ring_buffer.stats();
        let mut snap = self.health.lock().clone();
        snap.buffered_bytes = stats.total_bytes;
        snap.max_bytes = stats.max_bytes;
        snap.buffered_secs = (stats.video_duration_100ns as f32) / (TICKS_PER_SECOND as f32);
        if let Some(ref rec) = *self.manual_rec.lock() {
            snap.manual_recording = true;
            snap.manual_recording_secs = rec.elapsed_secs();
        } else {
            snap.manual_recording = false;
            snap.manual_recording_secs = 0.0;
        }
        snap
    }

    pub fn drain_events(&self) -> Vec<EngineEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    /// Starts background Instant Replay capture & encoding into the RAM ring buffer.
    pub fn start(&mut self, config: &Config) {
        self.start_with_hdr_override(config, HdrMode::Auto);
    }

    /// Starts Instant Replay with an explicit HDR override (used by `--hdr-smoke`).
    pub fn start_with_hdr_override(&mut self, config: &Config, hdr_mode: HdrMode) {
        self.replay_user_enabled = true;
        self.manual_started_capture = false;
        self.start_pipeline_internal(config, hdr_mode);
    }

    fn start_pipeline_internal(&mut self, config: &Config, hdr_mode: HdrMode) {
        if self.capture_handle.is_some() {
            return;
        }

        let mut profile = CaptureProfile::from(config);
        profile.hdr_mode = hdr_mode;
        let max_dur_100ns = secs_to_ticks_100ns(profile.replay_duration_secs as u64)
            .unwrap_or(120 * TICKS_PER_SECOND);
        let max_bytes = resolve_auto_ram_bytes(config);
        self.ring_buffer.reconfigure(max_dur_100ns, max_bytes);
        self.ring_buffer.clear();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        self.live_replay_duration_secs
            .store(profile.replay_duration_secs, Ordering::Release);
        let rb_clone = self.ring_buffer.clone();
        let dur_secs_clone = Arc::clone(&self.live_replay_duration_secs);
        let health_clone = Arc::clone(&self.health);
        let manual_rec_v = Arc::clone(&self.manual_rec);
        let force_idr_v = Arc::clone(&self.force_idr_req);
        let screenshot_v = Arc::clone(&self.screenshot_req);
        let ev_tx = self.event_tx.clone();
        let clock = self.clock;
        let wake_hwnd = self.wake_hwnd_raw;
        let prof_clone = profile.clone();

        set_health_state(&health_clone, CaptureState::Starting, None, &ev_tx, wake_hwnd);

        let handle = thread::Builder::new()
            .name("shadowrs-capture-encode".into())
            .spawn(move || {
                capture_encode_worker(
                    prof_clone,
                    clock,
                    rb_clone,
                    dur_secs_clone,
                    health_clone,
                    manual_rec_v,
                    force_idr_v,
                    screenshot_v,
                    ev_tx,
                    wake_hwnd,
                    stop_clone,
                );
            })
            .ok();

        self.capture_stop = Some(stop);
        self.capture_handle = handle;
        self.start_audio_workers(&profile);
        self.active_profile = Some(profile);
    }

    fn start_audio_workers(&mut self, profile: &CaptureProfile) {
        self.stop_audio_workers();

        let audio_stop = Arc::new(AudioStopSignal::new());
        let mut audio_handles = Vec::with_capacity(2);
        let clock = self.clock;

        // Case A: No apps split -> single zero-overhead SystemLoopback ("Основной звук").
        // Case B: 1+ apps split -> checked apps on dedicated tracks, all unchecked apps software-mixed
        //         into a single "Основной звук" AAC track (zero echo/duplication).
        if profile.split_audio_apps.is_empty() {
            let a_stop = Arc::clone(&audio_stop);
            let rb = self.ring_buffer.clone();
            let h = Arc::clone(&self.health);
            let ctrls = Arc::clone(&self.audio_controls);
            let mrec = Arc::clone(&self.manual_rec);
            let dev_id = profile.system_audio_device_id.clone();
            if let Ok(handle) = thread::Builder::new()
                .name("shadowrs-audio-sys".into())
                .spawn(move || {
                    audio_capture_encode_worker(
                        AudioSourceKind::SystemLoopback,
                        TrackKind::SystemAudio,
                        192_000,
                        dev_id,
                        clock,
                        rb,
                        h,
                        ctrls,
                        mrec,
                        a_stop,
                    );
                })
            {
                audio_handles.push(handle);
            }
        } else {
            {
                let mut h = self.health.lock();
                h.system_audio_status = "Основной микс + раздельные приложения".into();
            }
            let a_stop = Arc::clone(&audio_stop);
            let rb = self.ring_buffer.clone();
            let h = Arc::clone(&self.health);
            let ctrls = Arc::clone(&self.audio_controls);
            let mrec = Arc::clone(&self.manual_rec);
            if let Ok(handle) = thread::Builder::new()
                .name("shadowrs-audio-apps".into())
                .spawn(move || {
                    split_mix_audio_supervisor_worker(clock, rb, h, ctrls, mrec, a_stop);
                })
            {
                audio_handles.push(handle);
            }
        }

        // Microphone -> always its own 48kHz stereo AAC-LC @ 128 kbps track ("Микрофон").
        {
            let a_stop = Arc::clone(&audio_stop);
            let rb = self.ring_buffer.clone();
            let h = Arc::clone(&self.health);
            let ctrls = Arc::clone(&self.audio_controls);
            let mrec = Arc::clone(&self.manual_rec);
            let dev_id = profile.mic_audio_device_id.clone();
            if let Ok(handle) = thread::Builder::new()
                .name("shadowrs-audio-mic".into())
                .spawn(move || {
                    audio_capture_encode_worker(
                        AudioSourceKind::Microphone,
                        TrackKind::MicAudio,
                        128_000,
                        dev_id,
                        clock,
                        rb,
                        h,
                        ctrls,
                        mrec,
                        a_stop,
                    );
                })
            {
                audio_handles.push(handle);
            }
        }

        self.audio_stop = Some(audio_stop);
        self.audio_handles = audio_handles;
    }

    fn stop_audio_workers(&mut self) {
        if let Some(a_stop) = self.audio_stop.take() {
            a_stop.signal();
        }
        for handle in self.audio_handles.drain(..) {
            let _ = handle.join();
        }
        let mut h = self.health.lock();
        h.system_audio_status = "Остановлен".into();
        h.mic_audio_status = "Остановлен".into();
        h.active_app_audio_tracks.clear();
    }

    /// Stops background Instant Replay cleanly and joins all capture/audio threads.
    pub fn stop(&mut self) {
        self.replay_user_enabled = false;
        self.manual_started_capture = false;
        if self.is_manual_recording() {
            let _ = self.stop_manual_recording();
        }
        self.stop_pipeline_internal();
    }

    fn stop_pipeline_internal(&mut self) {
        if let Some(stop) = self.capture_stop.take() {
            stop.store(true, Ordering::Release);
        }
        if let Some(a_stop) = self.audio_stop.take() {
            a_stop.signal();
        }
        if let Some(handle) = self.capture_handle.take() {
            let _ = handle.join();
        }
        for handle in self.audio_handles.drain(..) {
            let _ = handle.join();
        }
        {
            let mut h = self.health.lock();
            h.actual_fps = 0.0;
            h.encode_frame_ms = 0.0;
            h.system_audio_status = "Остановлен".into();
            h.mic_audio_status = "Остановлен".into();
            h.active_app_audio_tracks.clear();
        }
        self.active_profile = None;
        set_health_state(
            &self.health,
            CaptureState::Stopped,
            None,
            &self.event_tx,
            self.wake_hwnd_raw,
        );
    }

    /// Applies updated settings live, restarting only the affected workers if needed.
    pub fn apply_config(&mut self, config: &Config) {
        self.set_mic_muted(config.mic_muted);
        *self.audio_controls.split_apps.lock() = config.split_audio_apps.clone();
        self.live_replay_duration_secs
            .store(config.replay_duration_secs, Ordering::Release);

        let max_dur_100ns = secs_to_ticks_100ns(config.replay_duration_secs as u64)
            .unwrap_or(120 * TICKS_PER_SECOND);
        let max_bytes = resolve_auto_ram_bytes(config);
        self.ring_buffer.reconfigure(max_dur_100ns, max_bytes);

        let new_profile = CaptureProfile::from(config);
        let (needs_video_restart, needs_audio_restart) =
            if let Some(cur) = self.active_profile.as_ref() {
                let video_changed = cur.codec != new_profile.codec
                    || cur.record_resolution != new_profile.record_resolution
                    || cur.fps != new_profile.fps
                    || cur.cfr_pacing != new_profile.cfr_pacing
                    || cur.monitor_device_name != new_profile.monitor_device_name;
                let cur_has_splits = !cur.split_audio_apps.is_empty();
                let new_has_splits = !new_profile.split_audio_apps.is_empty();
                let audio_changed = cur.system_audio_device_id != new_profile.system_audio_device_id
                    || cur.mic_audio_device_id != new_profile.mic_audio_device_id
                    || cur_has_splits != new_has_splits;
                (video_changed, audio_changed)
            } else {
                (false, false)
            };

        if needs_video_restart {
            let keep_replay_on = self.replay_user_enabled;
            self.stop();
            if keep_replay_on {
                self.start(config);
            }
        } else if needs_audio_restart && self.is_running() {
            self.start_audio_workers(&new_profile);
            self.active_profile = Some(new_profile);
        } else if let Some(ref mut cur) = self.active_profile {
            cur.replay_duration_secs = new_profile.replay_duration_secs;
            cur.split_audio_apps = new_profile.split_audio_apps;
        }
    }

    /// Triggers an asynchronous zero-copy Instant Replay save (`Alt+F10`).
    /// Pass `preferred_hwnd` (the game window active before opening the overlay) so saving
    /// from inside the overlay still files the clip under the actual game folder.
    pub fn trigger_save_replay(&self, config: &Config, preferred_hwnd: Option<HWND>) -> bool {
        let Some(ref tx) = self.save_tx else {
            return false;
        };
        let game_label = get_game_info_for_hwnd(preferred_hwnd).map(|info| info.game_label);
        let job = SaveReplayJob {
            duration_secs: config.replay_duration_secs,
            output_dir: config.output_dir.clone(),
            sort_by_game_folder: config.sort_by_game_folder,
            game_label,
            explicit_output_path: None,
            reply_tx: None,
        };
        tx.try_send(job).is_ok()
    }

    /// Synchronously saves the current replay buffer to `explicit_path` (smoke test helper).
    pub fn save_replay_blocking(
        &self,
        duration_secs: u32,
        explicit_path: PathBuf,
    ) -> Result<MuxResult, String> {
        let Some(ref tx) = self.save_tx else {
            return Err("Save worker not running".into());
        };
        let (reply_tx, reply_rx) = bounded(1);
        let job = SaveReplayJob {
            duration_secs,
            output_dir: explicit_path
                .parent()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(".")),
            sort_by_game_folder: false,
            game_label: None,
            explicit_output_path: Some(explicit_path),
            reply_tx: Some(reply_tx),
        };
        tx.send(job).map_err(|e| format!("send save job failed: {e}"))?;
        reply_rx
            .recv_timeout(Duration::from_secs(15))
            .map_err(|e| format!("wait for save job failed: {e}"))?
    }

    /// Starts streaming manual recording (`Alt+F9`) sharing the active NVENC + AAC pipeline.
    pub fn start_manual_recording(
        &mut self,
        config: &Config,
        explicit_path: Option<PathBuf>,
        preferred_hwnd: Option<HWND>,
    ) -> Result<PathBuf, String> {
        if self.is_manual_recording() {
            return Err("Ручная запись уже идёт".into());
        }
        if !self.is_running() {
            self.manual_started_capture = !self.replay_user_enabled;
            self.start_pipeline_internal(config, HdrMode::Auto);
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if self
                    .ring_buffer
                    .current_headers()
                    .and_then(|h| h.video.clone())
                    .is_some()
                {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }

        let headers = self
            .ring_buffer
            .current_headers()
            .ok_or_else(|| "Энкодер ещё не готов (нет заголовков видео)".to_string())?;
        let vcfg = headers
            .video
            .clone()
            .ok_or_else(|| "Видеопоток ещё не инициализирован".to_string())?;

        let final_path = if let Some(p) = explicit_path {
            p
        } else {
            let game_label = get_game_info_for_hwnd(preferred_hwnd).map(|info| info.game_label);
            generate_unique_clip_path(
                &config.output_dir,
                game_label.as_deref(),
                config.sort_by_game_folder,
                "Recording",
                Local::now(),
                "mp4",
            )
            .map_err(|e| e.to_string())?
        };

        let mut writer = StreamingMp4Writer::create(
            final_path.clone(),
            vcfg,
            headers.system_audio.clone(),
            headers.mic_audio.clone(),
        )
        .map_err(|e| e.to_string())?;
        for app_hdr in &headers.app_audio {
            writer.update_app_audio_config(
                app_hdr.slot,
                app_hdr.name.clone(),
                app_hdr.config.clone(),
            );
        }

        *self.manual_rec.lock() = Some(writer);
        self.force_idr_req.store(true, Ordering::Release);
        let _ = self.event_tx.try_send(EngineEvent::ManualRecordingStarted {
            path: final_path.clone(),
        });
        wake_ui(self.wake_hwnd_raw);
        Ok(final_path)
    }

    /// Stops active manual recording (`Alt+F9`), finalizes `moov`/`co64`, and renames `.part -> .mp4`.
    pub fn stop_manual_recording(&mut self) -> Result<Option<MuxResult>, String> {
        let Some(writer) = self.manual_rec.lock().take() else {
            return Ok(None);
        };
        let should_stop_temp_capture = self.manual_started_capture && !self.replay_user_enabled;
        self.manual_started_capture = false;

        let codec = self.health.lock().active_codec;
        let finish_res = writer.finish();
        if should_stop_temp_capture {
            self.stop_pipeline_internal();
        }

        match finish_res {
            Ok(mux) => {
                crate::log_info!(
                    Subsystem::Muxer,
                    "Manual recording finalized '{}' ({} frames, {} audio tracks, {:.1}s, {:.2} MiB)",
                    mux.output_path.display(),
                    mux.video_sample_count,
                    mux.audio_track_count,
                    mux.duration_ms as f64 / 1000.0,
                    mux.total_bytes as f64 / (1024.0 * 1024.0)
                );
                let _ = self.event_tx.try_send(EngineEvent::ManualRecordingSaved {
                    path: mux.output_path.clone(),
                    duration_ms: mux.duration_ms,
                    total_bytes: mux.total_bytes,
                    codec,
                });
                wake_ui(self.wake_hwnd_raw);
                Ok(Some(mux))
            }
            Err(err) => {
                let msg = err.to_string();
                crate::log_error!(Subsystem::Muxer, "Manual recording finalize failed: {msg}");
                let _ = self
                    .event_tx
                    .try_send(EngineEvent::ManualRecordingFailed(msg.clone()));
                wake_ui(self.wake_hwnd_raw);
                Err(msg)
            }
        }
    }

    /// Triggers an asynchronous GPU screenshot (`Alt+F1`) saved atomically as PNG.
    pub fn trigger_screenshot(
        &self,
        config: &Config,
        preferred_hwnd: Option<HWND>,
    ) -> Result<(), String> {
        let game_label = get_game_info_for_hwnd(preferred_hwnd).map(|info| info.game_label);
        let output_path = generate_unique_clip_path(
            &config.output_dir,
            game_label.as_deref(),
            config.sort_by_game_folder,
            "Screenshot",
            Local::now(),
            "png",
        )
        .map_err(|e| e.to_string())?;

        if self.is_running() {
            *self.screenshot_req.lock() = Some(ScreenshotRequest {
                output_path,
                reply_tx: None,
            });
            return Ok(());
        }

        let mon_name = config.monitor_device_name.clone();
        let clock = self.clock;
        let ev_tx = self.event_tx.clone();
        let wake_hwnd = self.wake_hwnd_raw;
        thread::Builder::new()
            .name("shadowrs-oneshot-shot".into())
            .spawn(move || {
                match capture_desktop_screenshot_on_demand(
                    mon_name.as_deref(),
                    true,
                    clock,
                    &output_path,
                ) {
                    Ok(shot) => {
                        let _ = ev_tx.try_send(EngineEvent::ScreenshotSaved {
                            path: shot.output_path,
                            width: shot.width,
                            height: shot.height,
                            total_bytes: shot.total_bytes,
                            was_hdr: shot.was_hdr_tonemapped,
                        });
                    }
                    Err(err) => {
                        let _ = ev_tx.try_send(EngineEvent::ScreenshotFailed(err));
                    }
                }
                wake_ui(wake_hwnd);
            })
            .map_err(|e| format!("Не удалось запустить поток снимка экрана: {e}"))?;
        Ok(())
    }

    /// Synchronously captures the next GPU frame into `explicit_path` as PNG (smoke test helper).
    pub fn trigger_screenshot_blocking(
        &self,
        explicit_path: PathBuf,
    ) -> Result<ScreenshotResult, String> {
        if !self.is_running() {
            return Err("Capture engine is not running".into());
        }
        let (tx, rx) = bounded(1);
        *self.screenshot_req.lock() = Some(ScreenshotRequest {
            output_path: explicit_path,
            reply_tx: Some(tx),
        });
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|e| format!("Screenshot timeout: {e}"))?
    }
}

impl Drop for ReplayEngine {
    fn drop(&mut self) {
        self.stop();
        self.save_tx = None;
        if let Some(h) = self.save_handle.take() {
            let _ = h.join();
        }
    }
}

fn wake_ui(wake_hwnd_raw: isize) {
    if wake_hwnd_raw != 0 {
        let hwnd = HWND(wake_hwnd_raw as *mut core::ffi::c_void);
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_ENGINE_WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

fn set_health_state(
    health: &Arc<Mutex<EngineHealth>>,
    state: CaptureState,
    err: Option<String>,
    ev_tx: &Sender<EngineEvent>,
    wake_hwnd: isize,
) {
    let changed = {
        let mut h = health.lock();
        let c = h.state != state;
        h.state = state;
        if err.is_some() {
            h.last_error = err;
        } else if state == CaptureState::Armed {
            h.last_error = None;
        }
        c
    };
    if changed {
        let _ = ev_tx.try_send(EngineEvent::StateChanged(state));
        wake_ui(wake_hwnd);
    }
}

fn save_worker_loop(
    rx: Receiver<SaveReplayJob>,
    ring_buffer: SharedReplayRingBuffer,
    ev_tx: Sender<EngineEvent>,
    wake_hwnd: isize,
) {
    while let Ok(job) = rx.recv() {
        let t0 = Instant::now();
        let dur_100ns =
            secs_to_ticks_100ns(job.duration_secs as u64).unwrap_or(120 * TICKS_PER_SECOND);

        let result: Result<(MuxResult, VideoCodec), String> = (|| {
            let snapshot = ring_buffer.snapshot_last(dur_100ns).ok_or_else(|| {
                "Буфер мгновенного повтора пока пуст (нет ключевого кадра)".to_string()
            })?;
            let codec = snapshot
                .headers
                .as_ref()
                .and_then(|h| h.video.as_ref())
                .map(|v| v.codec)
                .unwrap_or(VideoCodec::H264);

            let final_path = if let Some(explicit) = job.explicit_output_path {
                explicit
            } else {
                generate_unique_clip_path(
                    &job.output_dir,
                    job.game_label.as_deref(),
                    job.sort_by_game_folder,
                    "Replay",
                    Local::now(),
                    "mp4",
                )
                .map_err(|e| e.to_string())?
            };

            let mux = write_snapshot_mp4(&snapshot, &final_path).map_err(|e| e.to_string())?;
            Ok((mux, codec))
        })();

        let save_elapsed_ms = t0.elapsed().as_millis() as u64;

        match result {
            Ok((mux, codec)) => {
                crate::log_info!(
                    Subsystem::Muxer,
                    "Saved replay '{}' ({:?}, {} samples, {} KF, {} audio tracks, {:.1}s, {:.2} MiB) in {} ms",
                    mux.output_path.display(),
                    codec,
                    mux.video_sample_count,
                    mux.keyframe_count,
                    mux.audio_track_count,
                    mux.duration_ms as f64 / 1000.0,
                    mux.total_bytes as f64 / (1024.0 * 1024.0),
                    save_elapsed_ms
                );
                let _ = ev_tx.try_send(EngineEvent::ReplaySaved {
                    path: mux.output_path.clone(),
                    duration_ms: mux.duration_ms,
                    save_elapsed_ms,
                    total_bytes: mux.total_bytes,
                    codec,
                });
                wake_ui(wake_hwnd);
                if let Some(reply) = job.reply_tx {
                    let _ = reply.send(Ok(mux));
                }
            }
            Err(err) => {
                crate::log_error!(Subsystem::Muxer, "Replay save failed: {err}");
                let _ = ev_tx.try_send(EngineEvent::ReplaySaveFailed(err.clone()));
                wake_ui(wake_hwnd);
                if let Some(reply) = job.reply_tx {
                    let _ = reply.send(Err(err));
                }
            }
        }
    }
}

enum ActiveCapture {
    Wgc(WgcMonitorCapture),
    Dxgi {
        duplicator: DxgiDuplicator,
        copy_ring: Vec<ID3D11Texture2D>,
        cursor: usize,
        width: u32,
        height: u32,
    },
}

fn create_dxgi_copy_ring(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<Vec<ID3D11Texture2D>, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width.max(2),
        Height: height.max(2),
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut ring = Vec::with_capacity(GPU_FRAME_RING_CAPACITY);
    for _ in 0..GPU_FRAME_RING_CAPACITY {
        let mut tex_opt: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex_opt)) }
            .map_err(|e| format!("CreateTexture2D(DXGI ring): {e}"))?;
        ring.push(tex_opt.ok_or_else(|| "null texture".to_string())?);
    }
    Ok(ring)
}

/// High-resolution Windows waitable timer (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`) with
/// sub-millisecond spin tail for drift-free video CFR and audio mixer ticks.
struct HighResFrameTimer {
    handle: Option<HANDLE>,
}

impl HighResFrameTimer {
    fn new() -> Self {
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .ok();
        Self { handle }
    }

    fn wait_until(&self, target: Instant, stop: &AtomicBool) {
        const SPIN_TAIL: Duration = Duration::from_micros(650);
        const MAX_SLICE: Duration = Duration::from_millis(8);

        while !stop.load(Ordering::Acquire) {
            let now = Instant::now();
            if now >= target {
                return;
            }
            let rem = target.saturating_duration_since(now);
            if rem <= SPIN_TAIL {
                while !stop.load(Ordering::Acquire) && Instant::now() < target {
                    std::hint::spin_loop();
                }
                return;
            }

            let sleep_dur = (rem - SPIN_TAIL).min(MAX_SLICE);
            if let Some(h) = self.handle {
                let due_100ns = -((sleep_dur.as_nanos() / 100) as i64).max(1);
                let ok = unsafe { SetWaitableTimer(h, &due_100ns, 0, None, None, false) }.is_ok();
                if ok {
                    unsafe {
                        let _ = WaitForSingleObject(h, 25);
                    }
                    continue;
                }
            }
            thread::sleep(sleep_dur.min(Duration::from_millis(1)));
        }
    }
}

impl Drop for HighResFrameTimer {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

/// Exact rational wall-clock offset in nanoseconds for frame `frame_idx` at `fps`.
#[inline]
pub fn cfr_frame_offset_ns(frame_idx: u64, fps: u32) -> u64 {
    let f = fps.max(1) as u128;
    ((frame_idx as u128 * 1_000_000_000u128) / f) as u64
}

/// Exact rational QPC 100-ns PTS for frame `frame_idx` at `fps`, anchored at `origin_qpc_100ns`.
#[inline]
pub fn cfr_frame_pts_100ns(origin_qpc_100ns: i64, frame_idx: u64, fps: u32) -> i64 {
    let f = fps.max(1) as i128;
    let delta = ((frame_idx as i128) * (TICKS_PER_SECOND as i128)) / f;
    origin_qpc_100ns.saturating_add(delta as i64)
}

#[inline]
fn mix_tick_offset_ns(tick_idx: u64) -> u64 {
    ((tick_idx as u128 * AAC_FRAME_SAMPLES as u128 * 1_000_000_000u128)
        / (TARGET_SAMPLE_RATE as u128)) as u64
}

#[inline]
fn mix_tick_pts_100ns(origin_qpc_100ns: i64, tick_idx: u64) -> i64 {
    let delta = ((tick_idx as i128) * (AAC_FRAME_SAMPLES as i128) * (TICKS_PER_SECOND as i128))
        / (TARGET_SAMPLE_RATE as i128);
    origin_qpc_100ns.saturating_add(delta as i64)
}

#[allow(clippy::too_many_arguments)]
fn capture_encode_worker(
    profile: CaptureProfile,
    clock: QpcClock,
    ring_buffer: SharedReplayRingBuffer,
    live_replay_duration_secs: Arc<AtomicU32>,
    health: Arc<Mutex<EngineHealth>>,
    manual_rec: Arc<Mutex<Option<StreamingMp4Writer>>>,
    force_idr_req: Arc<AtomicBool>,
    screenshot_req: Arc<Mutex<Option<ScreenshotRequest>>>,
    ev_tx: Sender<EngineEvent>,
    wake_hwnd: isize,
    stop: Arc<AtomicBool>,
) {
    let _com = match ComGuard::mta() {
        Ok(g) => g,
        Err(err) => {
            crate::log_error!(Subsystem::Capture, "Capture worker MTA COM init failed: {err}");
            set_health_state(
                &health,
                CaptureState::Stopped,
                Some(err.to_string()),
                &ev_tx,
                wake_hwnd,
            );
            return;
        }
    };

    let fps = profile.fps.clamp(MIN_FPS, MAX_FPS);
    let frame_interval_dur = Duration::from_nanos((1_000_000_000u64 / fps as u64).max(1));
    let frame_timer = HighResFrameTimer::new();

    while !stop.load(Ordering::Acquire) {
        let monitor_info = resolve_monitor(profile.monitor_device_name.as_deref());
        let adapter_idx = monitor_info.as_ref().map(|m| m.adapter_index).unwrap_or(0);
        let output_idx = monitor_info.as_ref().map(|m| m.output_index).unwrap_or(0);
        let monitor_hdr = monitor_info.as_ref().is_some_and(|m| m.is_hdr);
        let monitor_label = monitor_info
            .as_ref()
            .map(crate::capture::MonitorInfo::display_label)
            .unwrap_or_else(|| "Основной монитор".to_string());

        let want_hdr10 = match profile.hdr_mode {
            HdrMode::Off => false,
            HdrMode::Auto => monitor_hdr && profile.codec != VideoCodec::H264,
            HdrMode::ForceOn => profile.codec != VideoCodec::H264,
        };

        let d3d = match create_shared_d3d11_device(Some(adapter_idx))
            .or_else(|_| create_shared_d3d11_device(Some(0)))
            .or_else(|_| create_shared_d3d11_device(None))
        {
            Ok(ctx) => ctx,
            Err(err) => {
                crate::log_error!(Subsystem::Capture, "Capture D3D11 init failed: {err}");
                set_health_state(
                    &health,
                    CaptureState::Recovering,
                    Some(err.to_string()),
                    &ev_tx,
                    wake_hwnd,
                );
                sleep_interruptible(&stop, Duration::from_millis(500));
                continue;
            }
        };

        // Always capture the entire selected monitor with cursor enabled.
        let hmon = monitor_info.as_ref().map(|m| m.hmonitor());
        let wgc_attempt = WgcMonitorCapture::start_for_monitor(
            d3d.device.clone(),
            d3d.context.clone(),
            hmon,
            true,
            want_hdr10,
            clock,
        )
        .map(|wgc| {
            (
                wgc,
                if want_hdr10 {
                    "Захват экрана HDR10 (WGC)"
                } else {
                    "Захват экрана (WGC)"
                },
            )
        });

        let (mut capture, cap_device, cap_context, cap_backend_name) = match wgc_attempt {
            Ok((wgc, label)) => (
                ActiveCapture::Wgc(wgc),
                d3d.device.clone(),
                d3d.context.clone(),
                label,
            ),
            Err(wgc_err) => {
                crate::log_warn!(
                    Subsystem::Capture,
                    "WGC init failed ({wgc_err}); falling back to DXGI Desktop Duplication"
                );
                match DxgiDuplicator::new(adapter_idx, output_idx, clock) {
                    Ok(dup) => {
                        let (w, h) = dup
                            .output_info()
                            .map(|o| (o.width, o.height))
                            .unwrap_or((1920, 1080));
                        let dev = dup.device().clone();
                        let ctx = dup.context().clone();
                        match create_dxgi_copy_ring(&dev, w, h) {
                            Ok(ring) => (
                                ActiveCapture::Dxgi {
                                    duplicator: dup,
                                    copy_ring: ring,
                                    cursor: 0,
                                    width: w,
                                    height: h,
                                },
                                dev,
                                ctx,
                                "Захват рабочего стола (DXGI)",
                            ),
                            Err(err) => {
                                set_health_state(
                                    &health,
                                    CaptureState::Recovering,
                                    Some(err),
                                    &ev_tx,
                                    wake_hwnd,
                                );
                                sleep_interruptible(&stop, Duration::from_millis(400));
                                continue;
                            }
                        }
                    }
                    Err(dxgi_err) => {
                        crate::log_error!(
                            Subsystem::Capture,
                            "Both WGC and DXGI init failed: {dxgi_err}"
                        );
                        set_health_state(
                            &health,
                            CaptureState::Recovering,
                            Some(dxgi_err.to_string()),
                            &ev_tx,
                            wake_hwnd,
                        );
                        sleep_interruptible(&stop, Duration::from_millis(500));
                        continue;
                    }
                }
            }
        };

        let gpu_queue: BoundedDropOldestQueue<CapturedGpuFrame> =
            BoundedDropOldestQueue::new(GPU_FRAME_RING_CAPACITY);
        let mut converter: Option<D3D11VideoConverter> = None;
        let mut encoder: Option<Box<dyn VideoEncoder>> = None;
        let mut active_gen: u64 = ring_buffer.stats().current_generation;
        let mut headers_synced = false;
        let mut last_frame: Option<CapturedGpuFrame> = None;
        let mut last_frame_seq: u64 = 0;
        let mut last_converted_seq: u64 = 0;
        let mut last_converted_tex: Option<ID3D11Texture2D> = None;
        let mut force_next_idr = true;
        let mut pacer_origin_instant = Instant::now();
        let mut pacer_origin_qpc = clock.now_100ns();
        let mut pacer_frame_idx: u64 = 0;
        let mut fps_window_start = Instant::now();
        let mut fps_window_frames: u32 = 0;
        let mut ema_encode_ms: f32 = 0.0;
        let mut encoded_frames: u64 = 0;

        {
            let mut h = health.lock();
            h.capture_backend = cap_backend_name.to_string();
            h.monitor_label = monitor_label;
            h.is_hdr10 = want_hdr10;
            h.fps = fps;
        }

        let mut needs_full_recovery = false;
        while !stop.load(Ordering::Acquire) && !needs_full_recovery {
            match &mut capture {
                ActiveCapture::Wgc(wgc) => match wgc.poll_latest_frame() {
                    WgcPollOutcome::Frame(frame) => {
                        let _ = gpu_queue.push_drop_oldest(frame);
                    }
                    WgcPollOutcome::NoNewFrame => {}
                    WgcPollOutcome::Resized { width, height } => {
                        crate::log_info!(
                            Subsystem::Capture,
                            "WGC capture resolution changed to {width}x{height}; resetting encoder"
                        );
                        converter = None;
                        encoder = None;
                        last_frame = None;
                        last_converted_tex = None;
                        last_converted_seq = 0;
                        gpu_queue.clear();
                        force_next_idr = true;
                    }
                    WgcPollOutcome::Error(err) => {
                        crate::log_warn!(Subsystem::Capture, "WGC poll error: {err}");
                        set_health_state(
                            &health,
                            CaptureState::Recovering,
                            Some(err.to_string()),
                            &ev_tx,
                            wake_hwnd,
                        );
                        needs_full_recovery = true;
                        break;
                    }
                },
                ActiveCapture::Dxgi {
                    duplicator,
                    copy_ring,
                    cursor,
                    width,
                    height,
                } => {
                    enum DxgiStep {
                        Ok,
                        Protected,
                        ReinitDuplication,
                        FullRecovery,
                    }
                    let step = match duplicator.acquire_next_frame(4) {
                        AcquireOutcome::Frame(acquired) => {
                            let dst = copy_ring[*cursor].clone();
                            *cursor = (*cursor + 1) % copy_ring.len();
                            unsafe {
                                cap_context.CopyResource(&dst, acquired.texture());
                            }
                            let frame = CapturedGpuFrame {
                                texture: dst,
                                width: *width,
                                height: *height,
                                is_hdr_fp16: false,
                                qpc_100ns: acquired.capture_qpc_100ns(),
                            };
                            drop(acquired);
                            let _ = gpu_queue.push_drop_oldest(frame);
                            DxgiStep::Ok
                        }
                        AcquireOutcome::Timeout | AcquireOutcome::NoNewFrame => DxgiStep::Ok,
                        AcquireOutcome::AccessDenied => DxgiStep::Protected,
                        AcquireOutcome::AccessLost => DxgiStep::ReinitDuplication,
                        AcquireOutcome::DeviceRemoved(_) | AcquireOutcome::Error(_) => {
                            DxgiStep::FullRecovery
                        }
                    };
                    match step {
                        DxgiStep::Ok => {}
                        DxgiStep::Protected => {
                            set_health_state(
                                &health,
                                CaptureState::ProtectedContent,
                                Some("Защищённый контент (DRM/UAC) — ожидание возврата".into()),
                                &ev_tx,
                                wake_hwnd,
                            );
                            sleep_interruptible(&stop, Duration::from_millis(250));
                            continue;
                        }
                        DxgiStep::ReinitDuplication => {
                            set_health_state(
                                &health,
                                CaptureState::Recovering,
                                Some("DXGI ACCESS_LOST — пересоздание дупликации".into()),
                                &ev_tx,
                                wake_hwnd,
                            );
                            if duplicator.try_reinit(false).is_err() {
                                needs_full_recovery = true;
                                break;
                            }
                            if let Some(info) = duplicator.output_info() {
                                if info.width != *width || info.height != *height {
                                    *width = info.width;
                                    *height = info.height;
                                    if let Ok(new_ring) =
                                        create_dxgi_copy_ring(&cap_device, *width, *height)
                                    {
                                        *copy_ring = new_ring;
                                        *cursor = 0;
                                    }
                                    drop(converter.take());
                                    drop(encoder.take());
                                    last_frame = None;
                                    last_converted_tex = None;
                                    last_converted_seq = 0;
                                    force_next_idr = true;
                                }
                            }
                            continue;
                        }
                        DxgiStep::FullRecovery => {
                            set_health_state(
                                &health,
                                CaptureState::Recovering,
                                Some("DXGI device lost — полный реинит D3D11".into()),
                                &ev_tx,
                                wake_hwnd,
                            );
                            needs_full_recovery = true;
                            break;
                        }
                    }
                }
            }

            if let Some(newest) = gpu_queue.pop_latest_discarding_stale() {
                last_frame = Some(newest);
                last_frame_seq = last_frame_seq.wrapping_add(1);
            }

            let target_instant =
                pacer_origin_instant + Duration::from_nanos(cfr_frame_offset_ns(pacer_frame_idx, fps));
            let now = Instant::now();
            if now < target_instant {
                let slice_end = (now + Duration::from_millis(4)).min(target_instant);
                frame_timer.wait_until(slice_end, &stop);
                if Instant::now() < target_instant {
                    continue;
                }
            } else if now.saturating_duration_since(target_instant) > frame_interval_dur * 4 {
                pacer_origin_instant = now;
                pacer_origin_qpc = clock.now_100ns();
                pacer_frame_idx = 0;
            }

            let cur_frame_idx = pacer_frame_idx;
            pacer_frame_idx = pacer_frame_idx.saturating_add(1);

            let Some(ref frame) = last_frame else {
                continue;
            };

            if let Some(req) = screenshot_req.lock().take() {
                match save_gpu_texture_as_png(&cap_device, &cap_context, &frame.texture, &req.output_path)
                {
                    Ok(shot) => {
                        crate::log_info!(
                            Subsystem::Clips,
                            "Saved screenshot '{}' ({}x{}, {} B, hdr_tonemapped={})",
                            shot.output_path.display(),
                            shot.width,
                            shot.height,
                            shot.total_bytes,
                            shot.was_hdr_tonemapped
                        );
                        let _ = ev_tx.try_send(EngineEvent::ScreenshotSaved {
                            path: shot.output_path.clone(),
                            width: shot.width,
                            height: shot.height,
                            total_bytes: shot.total_bytes,
                            was_hdr: shot.was_hdr_tonemapped,
                        });
                        wake_ui(wake_hwnd);
                        if let Some(reply) = req.reply_tx {
                            let _ = reply.send(Ok(shot));
                        }
                    }
                    Err(err) => {
                        crate::log_error!(Subsystem::Clips, "Screenshot failed: {err}");
                        let _ = ev_tx.try_send(EngineEvent::ScreenshotFailed(err.clone()));
                        wake_ui(wake_hwnd);
                        if let Some(reply) = req.reply_tx {
                            let _ = reply.send(Err(err));
                        }
                    }
                }
            }

            let (target_w, target_h) = profile
                .record_resolution
                .resolve_dimensions(frame.width, frame.height);
            let frame_is_hdr10 = frame.is_hdr_fp16 && profile.codec != VideoCodec::H264;

            let dims_changed = converter.as_ref().is_none_or(|c| {
                c.input_dimensions() != (frame.width.max(2), frame.height.max(2))
                    || c.output_dimensions() != (target_w, target_h)
            });
            if dims_changed || encoder.is_none() {
                drop(converter.take());
                drop(encoder.take());
                last_converted_tex = None;
                last_converted_seq = 0;

                match D3D11VideoConverter::new_scaled(
                    cap_device.clone(),
                    cap_context.clone(),
                    frame.width,
                    frame.height,
                    target_w,
                    target_h,
                    frame_is_hdr10,
                    fps,
                ) {
                    Ok(conv) => converter = Some(conv),
                    Err(err) => {
                        crate::log_error!(Subsystem::Encoder, "D3D11 converter init failed: {err}");
                        set_health_state(
                            &health,
                            CaptureState::Recovering,
                            Some(err.to_string()),
                            &ev_tx,
                            wake_hwnd,
                        );
                        needs_full_recovery = true;
                        break;
                    }
                }

                let cur_dur_secs = live_replay_duration_secs.load(Ordering::Acquire);
                let cur_dur_100ns = secs_to_ticks_100ns(cur_dur_secs as u64)
                    .unwrap_or(120 * TICKS_PER_SECOND);
                let auto_bitrate_kbps =
                    compute_auto_bitrate_kbps(target_w, target_h, fps, profile.codec);
                let auto_ram_mb = compute_auto_replay_ram_mb(
                    target_w,
                    target_h,
                    fps,
                    profile.codec,
                    cur_dur_secs,
                );
                ring_buffer.reconfigure(cur_dur_100ns, (auto_ram_mb as usize) * 1024 * 1024);

                let enc_params = VideoEncoderParams {
                    codec: profile.codec,
                    nvenc_profile: NvencProfile::MaxFps,
                    width: target_w,
                    height: target_h,
                    fps,
                    bitrate_kbps: auto_bitrate_kbps,
                    is_hdr10: frame_is_hdr10,
                };
                match create_video_encoder(&cap_device, &enc_params) {
                    Ok(enc) => {
                        let vcfg = enc.codec_config();
                        headers_synced = !vcfg.extra_data.is_empty();
                        let backend_name = enc.backend_name().to_string();
                        let active_codec = enc.codec();
                        active_gen = ring_buffer.update_video_codec_headers(vcfg);
                        {
                            let mut h = health.lock();
                            h.encoder_backend = backend_name;
                            h.active_codec = active_codec;
                            h.is_hdr10 = frame_is_hdr10;
                            h.width = target_w;
                            h.height = target_h;
                        }
                        encoder = Some(enc);
                        force_next_idr = true;
                        set_health_state(&health, CaptureState::Armed, None, &ev_tx, wake_hwnd);
                    }
                    Err(err) => {
                        crate::log_error!(Subsystem::Encoder, "Video encoder init failed: {err}");
                        set_health_state(
                            &health,
                            CaptureState::Recovering,
                            Some(err.to_string()),
                            &ev_tx,
                            wake_hwnd,
                        );
                        needs_full_recovery = true;
                        break;
                    }
                }
            }

            let (Some(ref mut conv), Some(ref mut enc)) = (converter.as_mut(), encoder.as_mut())
            else {
                continue;
            };

            let gpu_t0 = Instant::now();
            let nv12_tex = if last_converted_seq == last_frame_seq {
                if let Some(ref cached) = last_converted_tex {
                    cached.clone()
                } else {
                    match conv.convert(&frame.texture) {
                        Ok(t) => {
                            last_converted_seq = last_frame_seq;
                            last_converted_tex = Some(t.clone());
                            t
                        }
                        Err(err) => {
                            crate::log_warn!(Subsystem::Encoder, "D3D11 convert failed: {err}");
                            set_health_state(
                                &health,
                                CaptureState::Recovering,
                                Some(err.to_string()),
                                &ev_tx,
                                wake_hwnd,
                            );
                            needs_full_recovery = true;
                            break;
                        }
                    }
                }
            } else {
                match conv.convert(&frame.texture) {
                    Ok(t) => {
                        last_converted_seq = last_frame_seq;
                        last_converted_tex = Some(t.clone());
                        t
                    }
                    Err(err) => {
                        crate::log_warn!(Subsystem::Encoder, "D3D11 convert failed: {err}");
                        set_health_state(
                            &health,
                            CaptureState::Recovering,
                            Some(err.to_string()),
                            &ev_tx,
                            wake_hwnd,
                        );
                        needs_full_recovery = true;
                        break;
                    }
                }
            };

            let (pts_100ns, dur_100ns) = if profile.cfr_pacing {
                let p0 = cfr_frame_pts_100ns(pacer_origin_qpc, cur_frame_idx, fps);
                let p1 = cfr_frame_pts_100ns(pacer_origin_qpc, cur_frame_idx + 1, fps);
                (p0, (p1 - p0).max(1))
            } else {
                (clock.now_100ns(), (TICKS_PER_SECOND / fps as i64).max(1))
            };
            if force_idr_req.swap(false, Ordering::AcqRel) {
                force_next_idr = true;
            }
            match enc.encode_texture(&nv12_tex, pts_100ns, dur_100ns, force_next_idr) {
                Ok(packets) => {
                    let frame_ms = gpu_t0.elapsed().as_secs_f32() * 1000.0;
                    ema_encode_ms = if ema_encode_ms <= 0.001 {
                        frame_ms
                    } else {
                        ema_encode_ms * 0.88 + frame_ms * 0.12
                    };
                    fps_window_frames = fps_window_frames.saturating_add(1);
                    let window_elapsed = fps_window_start.elapsed().as_secs_f32();
                    let measured_fps_opt = if window_elapsed >= 0.5 {
                        let measured = (fps_window_frames as f32) / window_elapsed;
                        fps_window_start = Instant::now();
                        fps_window_frames = 0;
                        Some(measured)
                    } else {
                        None
                    };

                    force_next_idr = false;
                    if !headers_synced {
                        let vcfg = enc.codec_config();
                        if vcfg.extra_data.len() > 4 {
                            active_gen = ring_buffer.update_video_codec_headers(vcfg);
                            headers_synced = true;
                        }
                    }

                    for pkt in packets {
                        let media_pkt = MediaPacket {
                            track: TrackKind::Video,
                            pts_100ns: pkt.pts_100ns,
                            dts_100ns: pkt.dts_100ns,
                            duration_100ns: pkt.duration_100ns,
                            is_keyframe: pkt.is_keyframe,
                            codec_config_gen: active_gen,
                            payload: pkt.data,
                        };
                        if let Some(ref mut rec) = *manual_rec.lock() {
                            if let Err(err) = rec.push_packet(&media_pkt) {
                                crate::log_warn!(
                                    Subsystem::Muxer,
                                    "Manual recording video write error: {err}"
                                );
                            }
                        }
                        let _ = ring_buffer.push(media_pkt);
                        encoded_frames = encoded_frames.saturating_add(1);
                    }

                    {
                        let mut h = health.lock();
                        h.frames_encoded = encoded_frames;
                        h.frames_dropped = gpu_queue.dropped_count();
                        h.encode_frame_ms = ema_encode_ms;
                        if let Some(mfps) = measured_fps_opt {
                            h.actual_fps = mfps;
                        }
                    }
                    if health.lock().state != CaptureState::Armed {
                        set_health_state(&health, CaptureState::Armed, None, &ev_tx, wake_hwnd);
                    }
                }
                Err(EncoderError::DeviceLost(msg)) => {
                    crate::log_warn!(Subsystem::Encoder, "Encoder device lost: {msg}");
                    set_health_state(
                        &health,
                        CaptureState::Recovering,
                        Some(msg),
                        &ev_tx,
                        wake_hwnd,
                    );
                    needs_full_recovery = true;
                    break;
                }
                Err(err) => {
                    crate::log_warn!(Subsystem::Encoder, "Encode error: {err}");
                    set_health_state(
                        &health,
                        CaptureState::Recovering,
                        Some(err.to_string()),
                        &ev_tx,
                        wake_hwnd,
                    );
                    needs_full_recovery = true;
                    break;
                }
            }
        }

        if needs_full_recovery && !stop.load(Ordering::Acquire) {
            sleep_interruptible(&stop, Duration::from_millis(350));
        }
    }
}

fn sleep_interruptible(stop: &AtomicBool, total: Duration) {
    let deadline = Instant::now() + total;
    while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        thread::sleep(rem.min(Duration::from_millis(25)));
    }
}

#[allow(clippy::too_many_arguments)]
fn audio_capture_encode_worker(
    source_kind: AudioSourceKind,
    track_kind: TrackKind,
    bitrate_bps: u32,
    device_id: Option<String>,
    clock: QpcClock,
    ring_buffer: SharedReplayRingBuffer,
    health: Arc<Mutex<EngineHealth>>,
    controls: Arc<LiveAudioControls>,
    manual_rec: Arc<Mutex<Option<StreamingMp4Writer>>>,
    stop: Arc<AudioStopSignal>,
) {
    let subsys = match track_kind {
        TrackKind::SystemAudio => Subsystem::AudioSys,
        _ => Subsystem::AudioMic,
    };

    let _com = match ComGuard::mta() {
        Ok(g) => g,
        Err(err) => {
            crate::log_error!(subsys, "Audio worker MTA COM init failed: {err}");
            update_audio_health(&health, track_kind, format!("Ошибка COM: {err}"), None);
            return;
        }
    };

    let notifier = match AudioDeviceNotifier::register(source_kind) {
        Ok(n) => Some(n),
        Err(err) => {
            crate::log_warn!(
                subsys,
                "IMMNotificationClient registration failed (will still handle AUDCLNT_E_DEVICE_INVALIDATED): {err}"
            );
            None
        }
    };

    let mut encoder = match MfAacEncoder::new(bitrate_bps) {
        Ok(enc) => {
            ring_buffer.set_audio_codec_config(track_kind, enc.codec_config());
            if let Some(ref mut rec) = *manual_rec.lock() {
                rec.update_audio_config(track_kind, enc.codec_config());
            }
            enc
        }
        Err(err) => {
            crate::log_error!(subsys, "MF AAC-LC encoder init failed: {err}");
            update_audio_health(&health, track_kind, format!("Нет AAC: {err}"), None);
            return;
        }
    };

    let mut resampler = AudioResampler48k::new(48_000, 2);
    let mut encoded_packets = 0u64;

    while !stop.stop_flag.load(Ordering::Acquire) {
        let client = match WasapiCaptureClient::open(source_kind, device_id.clone()) {
            Ok(c) => {
                let fmt = c.format();
                resampler.reset(fmt.sample_rate, fmt.channels);
                ring_buffer.set_audio_codec_config(track_kind, encoder.codec_config());
                let status = format!(
                    "Вкл ({} Гц {}к → AAC {} кбит/с)",
                    fmt.sample_rate,
                    fmt.channels,
                    bitrate_bps / 1000
                );
                crate::log_info!(subsys, "WASAPI audio track ready: {status}");
                update_audio_health(&health, track_kind, status, Some(encoded_packets));
                c
            }
            Err(err) => {
                update_audio_health(&health, track_kind, format!("Нет устройства: {err}"), None);
                sleep_interruptible(&stop.stop_flag, Duration::from_millis(500));
                continue;
            }
        };

        let dev_ev = notifier.as_ref().map(AudioDeviceNotifier::event_handle);
        let stop_ev = stop.event_handle();

        while !stop.stop_flag.load(Ordering::Acquire) {
            if device_id.is_none() && notifier.as_ref().is_some_and(AudioDeviceNotifier::take_changed)
            {
                crate::log_info!(
                    subsys,
                    "Default audio endpoint changed via IMMNotificationClient; reconnecting..."
                );
                update_audio_health(&health, track_kind, "Смена устройства...".into(), None);
                break;
            }

            if client.is_event_driven() {
                let _ = client.wait_for_data_ex(stop_ev, dev_ev, 40);
            } else {
                sleep_interruptible(&stop.stop_flag, Duration::from_millis(15));
            }

            let mut needs_reconnect = false;
            loop {
                match client.read_next_chunk(&clock) {
                    AudioReadOutcome::Packet(chunk) => {
                        let muted = match track_kind {
                            TrackKind::MicAudio => controls.is_mic_muted(),
                            _ => false,
                        };

                        let pcm_48k = resampler.process_to_i16_stereo(&chunk.samples, 1.0, muted);
                        match encoder.encode_pcm_i16(&pcm_48k, chunk.qpc_100ns) {
                            Ok(aac_packets) => {
                                for pkt in aac_packets {
                                    let media_pkt = MediaPacket {
                                        track: track_kind,
                                        pts_100ns: pkt.pts_100ns,
                                        dts_100ns: pkt.pts_100ns,
                                        duration_100ns: pkt.duration_100ns,
                                        is_keyframe: true,
                                        codec_config_gen: 0,
                                        payload: pkt.data,
                                    };
                                    if let Some(ref mut rec) = *manual_rec.lock() {
                                        let _ = rec.push_packet(&media_pkt);
                                    }
                                    let _ = ring_buffer.push_audio_current_gen(media_pkt);
                                    encoded_packets = encoded_packets.saturating_add(1);
                                }
                                if encoded_packets.is_multiple_of(25) {
                                    update_audio_health(
                                        &health,
                                        track_kind,
                                        format!(
                                            "Вкл ({} Гц {}к → AAC {} кбит/с)",
                                            client.format().sample_rate,
                                            client.format().channels,
                                            bitrate_bps / 1000
                                        ),
                                        Some(encoded_packets),
                                    );
                                }
                            }
                            Err(err) => {
                                crate::log_warn!(subsys, "AAC encode error: {err}");
                            }
                        }
                    }
                    AudioReadOutcome::NoData => break,
                    AudioReadOutcome::DeviceInvalidated => {
                        crate::log_warn!(
                            subsys,
                            "AUDCLNT_E_DEVICE_INVALIDATED received; reconnecting audio endpoint..."
                        );
                        update_audio_health(&health, track_kind, "Переподключение...".into(), None);
                        needs_reconnect = true;
                        break;
                    }
                    AudioReadOutcome::Error(err) => {
                        crate::log_warn!(subsys, "WASAPI read error: {err}; reconnecting...");
                        update_audio_health(&health, track_kind, format!("Ошибка: {err}"), None);
                        needs_reconnect = true;
                        break;
                    }
                }
            }

            if needs_reconnect {
                break;
            }
        }

        drop(client);
        if !stop.stop_flag.load(Ordering::Acquire) {
            sleep_interruptible(&stop.stop_flag, Duration::from_millis(120));
        }
    }
}

fn update_audio_health(
    health: &Arc<Mutex<EngineHealth>>,
    track: TrackKind,
    status: String,
    packets: Option<u64>,
) {
    let mut h = health.lock();
    match track {
        TrackKind::SystemAudio => {
            h.system_audio_status = status;
            if let Some(p) = packets {
                h.system_audio_packets = p;
            }
        }
        TrackKind::MicAudio => {
            h.mic_audio_status = status;
            if let Some(p) = packets {
                h.mic_audio_packets = p;
            }
        }
        TrackKind::Video | TrackKind::AppAudio(_) => {}
    }
}

/// Bounded PCM ring for a single unchecked application feeding the shared `"Основной звук"` mixer.
struct MixSourceBuffer {
    samples: VecDeque<f32>,
    primed: bool,
}

impl MixSourceBuffer {
    fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(MIX_TICK_SAMPLES * 4),
            primed: false,
        }
    }

    fn push_samples(&mut self, incoming: &[f32]) {
        self.samples.extend(incoming.iter().copied());
        if self.samples.len() > MIX_SOURCE_MAX_SAMPLES {
            let excess = self.samples.len() - MIX_SOURCE_TRIM_TARGET;
            self.samples.drain(..excess);
        }
        if !self.primed && self.samples.len() >= MIX_TICK_SAMPLES {
            self.primed = true;
        }
    }

    fn drain_tick(&mut self, out: &mut Vec<f32>) {
        out.clear();
        if !self.primed {
            return;
        }
        if self.samples.len() >= MIX_TICK_SAMPLES {
            out.extend(self.samples.drain(..MIX_TICK_SAMPLES));
        } else {
            // Source ran dry (app paused/stopped audio): drain tail with a short linear fade-out
            // to prevent clicks, then wait for re-priming if it starts again.
            out.extend(self.samples.drain(..));
            let fade_pairs = (out.len() / 2).min(16);
            if fade_pairs > 0 {
                let start_pair = (out.len() / 2) - fade_pairs;
                for p in 0..fade_pairs {
                    let gain = 1.0 - ((p + 1) as f32 / fade_pairs as f32);
                    let idx = (start_pair + p) * 2;
                    out[idx] *= gain;
                    out[idx + 1] *= gain;
                }
            }
            self.primed = false;
        }
    }
}

type SharedMixSources = Arc<Mutex<Vec<Arc<Mutex<MixSourceBuffer>>>>>;

struct RunningSplitAppWorker {
    slot: u16,
    pid: u32,
    display_name: String,
    last_active_at: Instant,
    stop: Arc<AudioStopSignal>,
    handle: Option<JoinHandle<()>>,
}

impl RunningSplitAppWorker {
    fn stop_and_join(&mut self) {
        self.stop.signal();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct RunningMixReaderWorker {
    pid: u32,
    display_name: String,
    last_active_at: Instant,
    buffer: Arc<Mutex<MixSourceBuffer>>,
    stop: Arc<AudioStopSignal>,
    handle: Option<JoinHandle<()>>,
}

impl RunningMixReaderWorker {
    fn stop_and_join(&mut self) {
        self.stop.signal();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Idle grace period before tearing down an inactive per-app worker to save CPU/RAM.
const APP_AUDIO_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

/// Supervises Case B audio routing (`!split_audio_apps.is_empty()`):
/// - Checked active apps -> dedicated `ProcessLoopbackCapture` + `MfAacEncoder` (`TrackKind::AppAudio`)
/// - Unchecked active apps -> lightweight `ProcessLoopbackCapture` PCM readers summed into ONE
///   shared software mixer + ONE `MfAacEncoder` (`TrackKind::SystemAudio`, `"Основной звук"`).
fn split_mix_audio_supervisor_worker(
    clock: QpcClock,
    ring_buffer: SharedReplayRingBuffer,
    health: Arc<Mutex<EngineHealth>>,
    controls: Arc<LiveAudioControls>,
    manual_rec: Arc<Mutex<Option<StreamingMp4Writer>>>,
    stop: Arc<AudioStopSignal>,
) {
    let _com = match ComGuard::mta() {
        Ok(g) => g,
        Err(err) => {
            crate::log_warn!(
                Subsystem::AudioSys,
                "Split/mix audio supervisor COM init failed: {err}"
            );
            return;
        }
    };

    let shared_mix_sources: SharedMixSources = Arc::new(Mutex::new(Vec::new()));

    // Spawn ONE shared software mixer + AAC encoder thread producing Track 2 ("Основной звук").
    let mixer_handle = {
        let mix_srcs = Arc::clone(&shared_mix_sources);
        let rb = ring_buffer.clone();
        let h = Arc::clone(&health);
        let mrec = Arc::clone(&manual_rec);
        let mstop = Arc::clone(&stop);
        thread::Builder::new()
            .name("shadowrs-audio-mainmix".into())
            .spawn(move || {
                main_software_mixer_worker(clock, mix_srcs, rb, h, mrec, mstop);
            })
            .ok()
    };

    let mut slot_by_exe: HashMap<String, u16> = HashMap::new();
    let mut slot_last_used: [Option<Instant>; MAX_APP_AUDIO_TRACKS] = [None; MAX_APP_AUDIO_TRACKS];
    let mut next_slot: u16 = 0;
    let mut split_workers: HashMap<String, RunningSplitAppWorker> = HashMap::new();
    let mut mix_readers: HashMap<String, RunningMixReaderWorker> = HashMap::new();

    while !stop.stop_flag.load(Ordering::Acquire) {
        let now = Instant::now();
        let apps = enumerate_audio_apps();

        // Refresh activity timestamps for active apps in both maps.
        for app in &apps {
            if app.is_active {
                if let Some(w) = split_workers.get_mut(&app.exe_key) {
                    w.last_active_at = now;
                    slot_last_used[w.slot as usize] = Some(now);
                }
                if let Some(r) = mix_readers.get_mut(&app.exe_key) {
                    r.last_active_at = now;
                }
            }
        }

        // 1. Stop split workers that were unchecked, exited, or timed out after 15 s silence.
        let split_keys: Vec<String> = split_workers.keys().cloned().collect();
        for key in split_keys {
            let still_split = controls.is_split_app(&key);
            let (finished, idle_expired) = split_workers
                .get(&key)
                .map(|w| {
                    let fin = w.handle.as_ref().is_some_and(JoinHandle::is_finished);
                    let idle = now.saturating_duration_since(w.last_active_at) >= APP_AUDIO_IDLE_TIMEOUT;
                    (fin, idle)
                })
                .unwrap_or((true, true));
            if !still_split || finished || idle_expired {
                if let Some(mut w) = split_workers.remove(&key) {
                    crate::log_debug!(
                        Subsystem::AudioSys,
                        "Stopping split audio track '{}' (slot={}, still_split={}, idle_expired={})",
                        w.display_name,
                        w.slot,
                        still_split,
                        idle_expired
                    );
                    w.stop_and_join();
                }
            }
        }

        // 2. Stop unchecked mix readers that were checked (moved to split), exited, or timed out.
        let mix_keys: Vec<String> = mix_readers.keys().cloned().collect();
        for key in mix_keys {
            let now_split = controls.is_split_app(&key);
            let (finished, idle_expired) = mix_readers
                .get(&key)
                .map(|r| {
                    let fin = r.handle.as_ref().is_some_and(JoinHandle::is_finished);
                    let idle = now.saturating_duration_since(r.last_active_at) >= APP_AUDIO_IDLE_TIMEOUT;
                    (fin, idle)
                })
                .unwrap_or((true, true));
            if now_split || finished || idle_expired {
                if let Some(mut r) = mix_readers.remove(&key) {
                    shared_mix_sources
                        .lock()
                        .retain(|b| !Arc::ptr_eq(b, &r.buffer));
                    crate::log_debug!(
                        Subsystem::AudioSys,
                        "Stopping main-mix reader '{}' (moved_to_split={}, idle_expired={})",
                        r.display_name,
                        now_split,
                        idle_expired
                    );
                    r.stop_and_join();
                }
            }
        }

        // 3. Route every currently active app cleanly into EITHER split_workers OR mix_readers (never both).
        for app in &apps {
            if !app.is_active {
                continue;
            }
            if controls.is_split_app(&app.exe_key) {
                if let Some(existing) = split_workers.get(&app.exe_key) {
                    if existing.pid == app.pid {
                        continue;
                    }
                    if let Some(mut old) = split_workers.remove(&app.exe_key) {
                        old.stop_and_join();
                    }
                }
                let slot = if let Some(&s) = slot_by_exe.get(&app.exe_key) {
                    s
                } else if (next_slot as usize) < MAX_APP_AUDIO_TRACKS {
                    let s = next_slot;
                    next_slot += 1;
                    slot_by_exe.insert(app.exe_key.clone(), s);
                    s
                } else {
                    let busy_slots: Vec<u16> = split_workers.values().map(|w| w.slot).collect();
                    let recycled = (0..MAX_APP_AUDIO_TRACKS as u16)
                        .filter(|s| !busy_slots.contains(s))
                        .min_by_key(|s| slot_last_used[*s as usize]);
                    let Some(s) = recycled else {
                        continue;
                    };
                    slot_by_exe.retain(|_, v| *v != s);
                    slot_by_exe.insert(app.exe_key.clone(), s);
                    s
                };
                slot_last_used[slot as usize] = Some(now);

                let child_stop = Arc::new(AudioStopSignal::new());
                let cs_clone = Arc::clone(&child_stop);
                let rb = ring_buffer.clone();
                let mrec = Arc::clone(&manual_rec);
                let pid = app.pid;
                let label = app.display_name.clone();
                let thread_label = label.clone();

                if let Ok(handle) = thread::Builder::new()
                    .name(format!("shadowrs-split-aud-{slot}"))
                    .spawn(move || {
                        single_split_app_audio_worker(
                            slot,
                            pid,
                            thread_label,
                            clock,
                            rb,
                            mrec,
                            cs_clone,
                        );
                    })
                {
                    split_workers.insert(
                        app.exe_key.clone(),
                        RunningSplitAppWorker {
                            slot,
                            pid,
                            display_name: label,
                            last_active_at: now,
                            stop: child_stop,
                            handle: Some(handle),
                        },
                    );
                }
            } else {
                // Unchecked active app -> lightweight PCM reader feeding the shared "Основной звук" mix.
                if let Some(existing) = mix_readers.get(&app.exe_key) {
                    if existing.pid == app.pid {
                        continue;
                    }
                    if let Some(mut old) = mix_readers.remove(&app.exe_key) {
                        shared_mix_sources
                            .lock()
                            .retain(|b| !Arc::ptr_eq(b, &old.buffer));
                        old.stop_and_join();
                    }
                }
                let buffer = Arc::new(Mutex::new(MixSourceBuffer::new()));
                let buf_for_worker = Arc::clone(&buffer);
                shared_mix_sources.lock().push(Arc::clone(&buffer));

                let child_stop = Arc::new(AudioStopSignal::new());
                let cs_clone = Arc::clone(&child_stop);
                let pid = app.pid;
                let label = app.display_name.clone();
                let thread_label = label.clone();

                if let Ok(handle) = thread::Builder::new()
                    .name("shadowrs-mix-reader".into())
                    .spawn(move || {
                        unchecked_app_mix_reader_worker(
                            pid,
                            thread_label,
                            clock,
                            buf_for_worker,
                            cs_clone,
                        );
                    })
                {
                    mix_readers.insert(
                        app.exe_key.clone(),
                        RunningMixReaderWorker {
                            pid,
                            display_name: label,
                            last_active_at: now,
                            buffer,
                            stop: child_stop,
                            handle: Some(handle),
                        },
                    );
                } else {
                    shared_mix_sources
                        .lock()
                        .retain(|b| !Arc::ptr_eq(b, &buffer));
                }
            }
        }

        // Publish active split track names into EngineHealth.
        let mut names: Vec<(u16, String)> = split_workers
            .values()
            .map(|w| (w.slot, w.display_name.clone()))
            .collect();
        names.sort_by_key(|(s, _)| *s);
        health.lock().active_app_audio_tracks = names.into_iter().map(|(_, n)| n).collect();

        sleep_interruptible(&stop.stop_flag, Duration::from_millis(900));
    }

    for (_, mut w) in split_workers {
        w.stop_and_join();
    }
    for (_, mut r) in mix_readers {
        r.stop_and_join();
    }
    shared_mix_sources.lock().clear();
    if let Some(h) = mixer_handle {
        let _ = h.join();
    }
    health.lock().active_app_audio_tracks.clear();
}

/// Lightweight Process Loopback reader for an unchecked app: decodes 48 kHz stereo `f32` PCM
/// straight into its `MixSourceBuffer` with zero extra AAC encoders.
fn unchecked_app_mix_reader_worker(
    pid: u32,
    display_name: String,
    clock: QpcClock,
    buffer: Arc<Mutex<MixSourceBuffer>>,
    stop: Arc<AudioStopSignal>,
) {
    let _com = match ComGuard::mta() {
        Ok(g) => g,
        Err(_) => return,
    };

    let client = match ProcessLoopbackCapture::open(pid) {
        Ok(c) => c,
        Err(err) => {
            crate::log_debug!(
                Subsystem::AudioSys,
                "Main-mix ProcessLoopback open skipped for '{display_name}' (pid={pid}): {err}"
            );
            return;
        }
    };

    crate::log_info!(
        Subsystem::AudioSys,
        "Main-mix PCM reader attached: app='{display_name}' (pid={pid}) -> Основной звук"
    );

    let stop_ev = stop.event_handle();
    while !stop.stop_flag.load(Ordering::Acquire) {
        client.wait_for_data(stop_ev, 40);
        loop {
            match client.read_next_chunk(&clock) {
                AudioReadOutcome::Packet(chunk) => {
                    if !chunk.samples.is_empty() {
                        buffer.lock().push_samples(&chunk.samples);
                    }
                }
                AudioReadOutcome::NoData => break,
                AudioReadOutcome::DeviceInvalidated | AudioReadOutcome::Error(_) => return,
            }
        }
    }
}

/// Single paced software mixer + 192 kbps AAC-LC encoder summing every unchecked app into
/// `TrackKind::SystemAudio` ("Основной звук").
fn main_software_mixer_worker(
    clock: QpcClock,
    sources: SharedMixSources,
    ring_buffer: SharedReplayRingBuffer,
    health: Arc<Mutex<EngineHealth>>,
    manual_rec: Arc<Mutex<Option<StreamingMp4Writer>>>,
    stop: Arc<AudioStopSignal>,
) {
    let _com = match ComGuard::mta() {
        Ok(g) => g,
        Err(err) => {
            crate::log_error!(Subsystem::AudioSys, "Main software mixer COM init failed: {err}");
            return;
        }
    };

    let mut encoder = match MfAacEncoder::new(192_000) {
        Ok(enc) => {
            ring_buffer.set_audio_codec_config(TrackKind::SystemAudio, enc.codec_config());
            if let Some(ref mut rec) = *manual_rec.lock() {
                rec.update_audio_config(TrackKind::SystemAudio, enc.codec_config());
            }
            enc
        }
        Err(err) => {
            crate::log_error!(Subsystem::AudioSys, "Main software mixer AAC init failed: {err}");
            update_audio_health(
                &health,
                TrackKind::SystemAudio,
                format!("Нет AAC: {err}"),
                None,
            );
            return;
        }
    };

    let timer = HighResFrameTimer::new();
    let mut origin_instant = Instant::now();
    let mut origin_qpc = clock.now_100ns();
    let mut tick_idx: u64 = 0;
    let mut encoded_packets: u64 = 0;
    let mut scratch_streams: Vec<Vec<f32>> = Vec::new();

    update_audio_health(
        &health,
        TrackKind::SystemAudio,
        "Основной звук (программный микс → AAC 192 кбит/с)".into(),
        Some(0),
    );

    while !stop.stop_flag.load(Ordering::Acquire) {
        let target_instant = origin_instant + Duration::from_nanos(mix_tick_offset_ns(tick_idx));
        let now = Instant::now();
        if now < target_instant {
            timer.wait_until(target_instant, &stop.stop_flag);
            if stop.stop_flag.load(Ordering::Acquire) {
                break;
            }
        } else if now.saturating_duration_since(target_instant) > Duration::from_millis(200) {
            origin_instant = now;
            origin_qpc = clock.now_100ns();
            tick_idx = 0;
        }

        let pts_100ns = mix_tick_pts_100ns(origin_qpc, tick_idx);
        tick_idx = tick_idx.saturating_add(1);

        // Drain 1024 stereo frames from each active unchecked app source.
        {
            let srcs = sources.lock();
            if scratch_streams.len() < srcs.len() {
                scratch_streams.resize_with(srcs.len(), || Vec::with_capacity(MIX_TICK_SAMPLES));
            }
            for (idx, src_arc) in srcs.iter().enumerate() {
                src_arc.lock().drain_tick(&mut scratch_streams[idx]);
            }
            for unused in scratch_streams.iter_mut().skip(srcs.len()) {
                unused.clear();
            }
        }

        let active_slices: Vec<&[f32]> = scratch_streams
            .iter()
            .filter(|v| !v.is_empty())
            .map(Vec::as_slice)
            .collect();
        let pcm_i16 = mix_f32_streams_soft_clip_to_i16(&active_slices, MIX_TICK_SAMPLES);

        if let Ok(aac_packets) = encoder.encode_pcm_i16(&pcm_i16, pts_100ns) {
            for pkt in aac_packets {
                let media_pkt = MediaPacket {
                    track: TrackKind::SystemAudio,
                    pts_100ns: pkt.pts_100ns,
                    dts_100ns: pkt.pts_100ns,
                    duration_100ns: pkt.duration_100ns,
                    is_keyframe: true,
                    codec_config_gen: 0,
                    payload: pkt.data,
                };
                if let Some(ref mut rec) = *manual_rec.lock() {
                    let _ = rec.push_packet(&media_pkt);
                }
                let _ = ring_buffer.push_audio_current_gen(media_pkt);
                encoded_packets = encoded_packets.saturating_add(1);
            }
            if encoded_packets.is_multiple_of(25) {
                update_audio_health(
                    &health,
                    TrackKind::SystemAudio,
                    "Основной звук (программный микс → AAC 192 кбит/с)".into(),
                    Some(encoded_packets),
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn single_split_app_audio_worker(
    slot: u16,
    pid: u32,
    display_name: String,
    clock: QpcClock,
    ring_buffer: SharedReplayRingBuffer,
    manual_rec: Arc<Mutex<Option<StreamingMp4Writer>>>,
    stop: Arc<AudioStopSignal>,
) {
    let _com = match ComGuard::mta() {
        Ok(g) => g,
        Err(_) => return,
    };

    let client = match ProcessLoopbackCapture::open(pid) {
        Ok(c) => c,
        Err(err) => {
            crate::log_debug!(
                Subsystem::AudioSys,
                "Split ProcessLoopback open skipped for '{display_name}' (pid={pid}): {err}"
            );
            return;
        }
    };

    let mut encoder = match MfAacEncoder::new(128_000) {
        Ok(enc) => enc,
        Err(err) => {
            crate::log_warn!(
                Subsystem::AudioSys,
                "AAC encoder init failed for split app '{display_name}': {err}"
            );
            return;
        }
    };

    let cfg = encoder.codec_config();
    ring_buffer.set_app_audio_codec_config(slot, display_name.clone(), cfg.clone());
    if let Some(ref mut rec) = *manual_rec.lock() {
        rec.update_app_audio_config(slot, display_name.clone(), cfg);
    }

    crate::log_info!(
        Subsystem::AudioSys,
        "Split app audio track ready: slot={slot} app='{display_name}' (pid={pid}) -> AAC 128 kbps"
    );

    let mut resampler =
        AudioResampler48k::new(client.format().sample_rate, client.format().channels);
    let stop_ev = stop.event_handle();
    let track_kind = TrackKind::AppAudio(slot);

    while !stop.stop_flag.load(Ordering::Acquire) {
        client.wait_for_data(stop_ev, 40);
        loop {
            match client.read_next_chunk(&clock) {
                AudioReadOutcome::Packet(chunk) => {
                    let pcm_48k = resampler.process_to_i16_stereo(&chunk.samples, 1.0, false);
                    if let Ok(aac_packets) = encoder.encode_pcm_i16(&pcm_48k, chunk.qpc_100ns) {
                        for pkt in aac_packets {
                            let media_pkt = MediaPacket {
                                track: track_kind,
                                pts_100ns: pkt.pts_100ns,
                                dts_100ns: pkt.pts_100ns,
                                duration_100ns: pkt.duration_100ns,
                                is_keyframe: true,
                                codec_config_gen: 0,
                                payload: pkt.data,
                            };
                            if let Some(ref mut rec) = *manual_rec.lock() {
                                let _ = rec.push_packet(&media_pkt);
                            }
                            let _ = ring_buffer.push_audio_current_gen(media_pkt);
                        }
                    }
                }
                AudioReadOutcome::NoData => break,
                AudioReadOutcome::DeviceInvalidated | AudioReadOutcome::Error(_) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_engine_starts_strictly_off_by_default() {
        let cfg = Config::default();
        let clock = QpcClock::new().expect("QPC clock");
        let engine = ReplayEngine::new(&cfg, clock, None);
        assert!(!engine.is_replay_enabled());
        assert!(!engine.is_running());
        assert!(!engine.is_manual_recording());
        assert_eq!(engine.health().state, CaptureState::Stopped);
        assert_eq!(engine.health().state.as_str(), "Выкл");
    }

    #[test]
    fn rational_cfr_pacing_is_exact_at_165_144_and_240_fps() {
        for fps in [60u32, 120, 144, 165, 240, 360] {
            let origin = 1_000_000_000i64;
            let after_1s_pts = cfr_frame_pts_100ns(origin, fps as u64, fps);
            assert_eq!(after_1s_pts - origin, TICKS_PER_SECOND, "drift at {fps} fps");
            assert_eq!(cfr_frame_offset_ns(fps as u64, fps), 1_000_000_000);

            let after_10s_pts = cfr_frame_pts_100ns(origin, (fps as u64) * 10, fps);
            assert_eq!(after_10s_pts - origin, TICKS_PER_SECOND * 10);

            for k in 0..(fps as u64) {
                let p0 = cfr_frame_pts_100ns(origin, k, fps);
                let p1 = cfr_frame_pts_100ns(origin, k + 1, fps);
                assert!(p1 > p0, "non-monotonic PTS at frame {k} ({fps} fps)");
            }
        }
    }

    #[test]
    fn record_resolution_keeps_native_and_never_upscales() {
        assert_eq!(RecordResolution::Native.resolve_dimensions(2560, 1440), (2560, 1440));
        assert_eq!(RecordResolution::P1440.resolve_dimensions(2560, 1440), (2560, 1440));
        assert_eq!(RecordResolution::P1080.resolve_dimensions(2560, 1440), (1920, 1080));
        assert_eq!(RecordResolution::P720.resolve_dimensions(2560, 1440), (1280, 720));

        assert_eq!(RecordResolution::Native.resolve_dimensions(1920, 1080), (1920, 1080));
        assert_eq!(RecordResolution::P1440.resolve_dimensions(1920, 1080), (1920, 1080));
        assert_eq!(RecordResolution::P1080.resolve_dimensions(1920, 1080), (1920, 1080));
        assert_eq!(RecordResolution::P720.resolve_dimensions(1920, 1080), (1280, 720));
    }

    #[test]
    fn software_mixer_sums_streams_with_soft_clipping_and_nan_safety() {
        // Below 0.85 threshold: exact linear sum; 1.00 gently compressed; 1.60 safely saturated <= 32767.
        let a = [0.25f32, -0.30, 0.60, 0.70, f32::NAN];
        let b = [0.25f32, -0.20, 0.40, 0.90, 0.50];
        let mixed = mix_f32_streams_soft_clip_to_i16(&[&a, &b], 5);
        assert_eq!(mixed.len(), 5);
        // 0.25 + 0.25 = 0.50 -> ~16384
        assert!((mixed[0] as i32 - 16384).abs() <= 2);
        // -0.30 + -0.20 = -0.50 -> ~-16384
        assert!((mixed[1] as i32 + 16384).abs() <= 2);
        // 0.60 + 0.40 = 1.00 -> soft clipped smoothly between 0.85 (27852) and 1.0 (32767)
        assert!(mixed[2] > 27_852 && mixed[2] < 32_767);
        // 0.70 + 0.90 = 1.60 -> heavily compressed, stays positive and monotonic
        assert!(mixed[3] > mixed[2]);
        // NaN ignored cleanly -> 0.50
        assert!((mixed[4] as i32 - 16384).abs() <= 2);

        // Empty streams produce exact silence.
        let silence = mix_f32_streams_soft_clip_to_i16(&[], 16);
        assert!(silence.iter().all(|&s| s == 0));
    }

    #[test]
    fn split_app_routing_partitions_checked_and_unchecked_apps() {
        let cfg = Config {
            split_audio_apps: vec!["discord.exe".into(), "spotify.exe".into()],
            ..Config::default()
        };
        let ctrls = LiveAudioControls::from_config(&cfg);
        assert!(ctrls.is_split_app("discord.exe"));
        assert!(ctrls.is_split_app("spotify.exe"));
        assert!(!ctrls.is_split_app("cs2.exe"));
        assert!(!ctrls.is_split_app("chrome.exe"));
    }

    #[test]
    fn case_b_split_mix_audio_supervisor_produces_main_mix_aac_packets_on_windows_11() {
        let _com = ComGuard::mta().expect("MTA COM init");
        let clock = QpcClock::new().expect("QPC clock");
        let rb = SharedReplayRingBuffer::new(15 * TICKS_PER_SECOND, 32 * 1024 * 1024);
        let health = Arc::new(Mutex::new(EngineHealth::default()));
        let cfg = Config {
            split_audio_apps: vec!["nonexistent_split_app.exe".into()],
            ..Config::default()
        };
        let controls = Arc::new(LiveAudioControls::from_config(&cfg));
        let manual_rec = Arc::new(Mutex::new(None));
        let stop = Arc::new(AudioStopSignal::new());

        let rb_w = rb.clone();
        let h_w = Arc::clone(&health);
        let c_w = Arc::clone(&controls);
        let m_w = Arc::clone(&manual_rec);
        let s_w = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("test-split-mix".into())
            .spawn(move || split_mix_audio_supervisor_worker(clock, rb_w, h_w, c_w, m_w, s_w))
            .expect("spawn split_mix_audio_supervisor_worker");

        thread::sleep(Duration::from_millis(650));
        stop.signal();
        let _ = handle.join();

        let headers = rb.current_headers().expect("codec headers registered");
        assert!(
            headers.system_audio.is_some(),
            "main software mixer must register SystemAudio AAC config"
        );
        let stats = rb.stats();
        assert!(
            stats.packet_count >= 10,
            "expected >= 10 mixed AAC packets in 650 ms, got {}",
            stats.packet_count
        );
    }
}

//! Built-in zero-copy hardware video player session with explicit per-stream Media Foundation
//! scheduling, timestamp-locked multi-track WASAPI audio mixing, anti-fast-forward pacing, and
//! deterministic synchronous shutdown (`close()`).

pub mod audio_out;
pub mod mf_decode;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, Receiver, Sender};
use parking_lot::Mutex;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11ShaderResourceView,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::encode::mf_audio::TARGET_SAMPLE_RATE;
use crate::logging::Subsystem;
use crate::platform::com::ComGuard;
use crate::platform::win32::WM_HOTKEY_WAKE;
use crate::player::audio_out::{
    mix_multi_stereo_f32, PlayerAudioControls, SharedPlayerAudioControls, WasapiAudioOut,
};
use crate::player::mf_decode::{
    AudioReadResult, DecodedMediaInfo, MfVideoDecoder, VideoReadResult,
};

const AUDIO_CHUNK_FRAMES: usize = 960; // 20 ms @ 48 kHz
const AUDIO_QUEUE_MAX_SAMPLES: usize = (TARGET_SAMPLE_RATE as usize) * 2 * 2; // 2 s stereo cap
const AUDIO_LOOKAHEAD_100NS: i64 = 1_800_000; // 180 ms ahead of playback clock
const AUDIO_LAG_DROP_THRESHOLD_100NS: i64 = 1_200_000; // Trim audio if >120 ms behind video
const SEEK_MAX_DECODE_FRAMES: usize = 600; // Handles up to 10s GOPs at 60fps / 5s at 120fps

#[derive(Debug, Clone, Copy)]
pub enum PlayerCommand {
    Play,
    Pause,
    TogglePlay,
    Seek(i64),
    StepFrames(i32),
    Stop,
}

#[derive(Debug, Clone)]
pub struct PlayerSnapshot {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration_100ns: i64,
    pub position_100ns: i64,
    pub audio_track_count: usize,
    pub audio_track_names: Vec<String>,
    pub playing: bool,
    pub ended: bool,
    pub hardware_accel: bool,
    pub is_hdr10: bool,
    pub frame_counter: u64,
    pub last_error: Option<String>,
}

/// Pure pacing decision for presenting a decoded video frame at `pts_100ns`.
/// Prevents both playback stalls and fast-forward catchup bursts after transient I/O or GPU stalls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacingDecision {
    /// Frame is early by `wait_100ns`; sleep before presenting.
    Wait(i64),
    /// Frame is on time (or within minor jitter); present immediately.
    PresentNow,
    /// Frame is moderately late during a transient stall; skip displaying instead of blasting
    /// back-to-back frames at fast-forward speed.
    DropLate,
    /// Large timestamp discontinuity or sustained decode lag; re-anchor clock cleanly to
    /// `pts_100ns` and present at exact 1.0x speed.
    ReanchorAndPresent,
}

pub fn decide_video_pacing(
    pts_100ns: i64,
    prev_pts_100ns: i64,
    clock_pts_100ns: i64,
    consecutive_drops: u32,
) -> PacingDecision {
    // Re-anchor cleanly on large backwards or forwards timestamp discontinuities.
    if pts_100ns + 2_000_000 < prev_pts_100ns || pts_100ns > clock_pts_100ns + 5_000_000 {
        return PacingDecision::ReanchorAndPresent;
    }

    let delta = pts_100ns - clock_pts_100ns;
    if delta > 20_000 {
        // More than 2 ms early -> wait cleanly for the exact presentation timestamp.
        PacingDecision::Wait(delta)
    } else if delta >= -650_000 {
        // Within [-65 ms .. +2 ms] -> present right away.
        PacingDecision::PresentNow
    } else if delta >= -5_000_000 && consecutive_drops < 4 {
        // Transient decode hiccup (65 ms .. 500 ms late) -> drop stale frame silently.
        PacingDecision::DropLate
    } else {
        // Sustained lag (> 500 ms or 4+ consecutive drops) -> re-anchor clock to 1.0x speed.
        PacingDecision::ReanchorAndPresent
    }
}

#[derive(Default)]
struct AudioTrackQueue {
    samples: VecDeque<f32>, // interleaved 48 kHz stereo
    front_pts_100ns: Option<i64>,
    eos: bool,
}

impl AudioTrackQueue {
    fn clear(&mut self) {
        self.samples.clear();
        self.front_pts_100ns = None;
        self.eos = false;
    }

    fn queued_duration_100ns(&self) -> i64 {
        let frames = (self.samples.len() / 2) as i64;
        (frames.saturating_mul(10_000_000)) / (TARGET_SAMPLE_RATE as i64)
    }

    fn tail_pts_100ns(&self) -> Option<i64> {
        self.front_pts_100ns
            .map(|start| start.saturating_add(self.queued_duration_100ns()))
    }

    /// Appends decoded 48 kHz stereo samples while discarding any samples older than `min_pts_100ns`
    /// so audio aligns to the exact millisecond after a seek.
    fn push_aligned(&mut self, pts_100ns: i64, chunk: &[f32], min_pts_100ns: i64) {
        let total_frames = chunk.len() / 2;
        if total_frames == 0 {
            return;
        }
        let chunk_dur = ((total_frames as i64).saturating_mul(10_000_000))
            / (TARGET_SAMPLE_RATE as i64);
        let chunk_end = pts_100ns.saturating_add(chunk_dur);
        if chunk_end <= min_pts_100ns {
            return;
        }

        let (start_frame, effective_pts) = if pts_100ns < min_pts_100ns {
            let skip_100ns = min_pts_100ns - pts_100ns;
            let skip_frames = ((skip_100ns.saturating_mul(TARGET_SAMPLE_RATE as i64)) / 10_000_000)
                as usize;
            let clamped = skip_frames.min(total_frames);
            (clamped, min_pts_100ns)
        } else {
            (0, pts_100ns)
        };

        if start_frame >= total_frames {
            return;
        }

        if self.samples.is_empty() {
            self.front_pts_100ns = Some(effective_pts);
        }
        self.samples.extend(&chunk[start_frame * 2..]);
        while self.samples.len() > AUDIO_QUEUE_MAX_SAMPLES {
            let excess_frames = (self.samples.len() - AUDIO_QUEUE_MAX_SAMPLES) / 2;
            let drop_floats = excess_frames * 2;
            self.samples.drain(..drop_floats);
            if let Some(ref mut front) = self.front_pts_100ns {
                let adv = ((excess_frames as i64).saturating_mul(10_000_000))
                    / (TARGET_SAMPLE_RATE as i64);
                *front = front.saturating_add(adv);
            }
        }
    }

    /// Drops stale queued samples if `front_pts_100ns` lags far behind `clock_pts_100ns`.
    fn trim_lagging_behind(&mut self, clock_pts_100ns: i64) {
        let Some(front) = self.front_pts_100ns else {
            return;
        };
        let lag = clock_pts_100ns - front;
        if lag <= AUDIO_LAG_DROP_THRESHOLD_100NS {
            return;
        }
        let drop_frames = ((lag.saturating_mul(TARGET_SAMPLE_RATE as i64)) / 10_000_000) as usize;
        let avail_frames = self.samples.len() / 2;
        let actual_drop = drop_frames.min(avail_frames);
        if actual_drop > 0 {
            self.samples.drain(..actual_drop * 2);
            let adv =
                ((actual_drop as i64).saturating_mul(10_000_000)) / (TARGET_SAMPLE_RATE as i64);
            self.front_pts_100ns = if self.samples.is_empty() {
                None
            } else {
                Some(front.saturating_add(adv))
            };
        }
    }

    fn consume_floats(&mut self, count: usize) {
        let drop_n = count.min(self.samples.len()) & !1;
        if drop_n == 0 {
            return;
        }
        self.samples.drain(..drop_n);
        if let Some(ref mut front) = self.front_pts_100ns {
            let frames = (drop_n / 2) as i64;
            let adv = (frames.saturating_mul(10_000_000)) / (TARGET_SAMPLE_RATE as i64);
            *front = front.saturating_add(adv);
        }
        if self.samples.is_empty() {
            self.front_pts_100ns = None;
        }
    }
}

struct PlayerSharedState {
    width: AtomicU32,
    height: AtomicU32,
    fps_milli: AtomicU32,
    duration_100ns: AtomicI64,
    position_100ns: AtomicI64,
    audio_track_count: AtomicU32,
    audio_track_names: Vec<String>,
    playing: AtomicBool,
    ended: AtomicBool,
    hardware_accel: AtomicBool,
    is_hdr10: AtomicBool,
    frame_counter: AtomicU64,
    live_srv: Mutex<(u64, SendSrv)>,
    last_error: Mutex<Option<String>>,
}

impl PlayerSharedState {
    fn from_info(info: &DecodedMediaInfo, srv_version: u64, srv: SendSrv) -> Self {
        Self {
            width: AtomicU32::new(info.width),
            height: AtomicU32::new(info.height),
            fps_milli: AtomicU32::new((info.fps_f64() * 1000.0).round() as u32),
            duration_100ns: AtomicI64::new(info.duration_100ns),
            position_100ns: AtomicI64::new(0),
            audio_track_count: AtomicU32::new(info.audio_stream_indices.len() as u32),
            audio_track_names: info.audio_track_names.clone(),
            playing: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            hardware_accel: AtomicBool::new(info.hardware_accel),
            is_hdr10: AtomicBool::new(info.is_hdr10),
            frame_counter: AtomicU64::new(0),
            live_srv: Mutex::new((srv_version, srv)),
            last_error: Mutex::new(None),
        }
    }

    fn sync_srv_if_changed(&self, version: u64, srv: &ID3D11ShaderResourceView) {
        let mut guard = self.live_srv.lock();
        if guard.0 != version {
            *guard = (version, SendSrv(srv.clone()));
        }
    }

    fn snapshot(&self) -> PlayerSnapshot {
        PlayerSnapshot {
            width: self.width.load(Ordering::Relaxed),
            height: self.height.load(Ordering::Relaxed),
            fps: (self.fps_milli.load(Ordering::Relaxed) as f64) / 1000.0,
            duration_100ns: self.duration_100ns.load(Ordering::Acquire),
            position_100ns: self.position_100ns.load(Ordering::Acquire),
            audio_track_count: self.audio_track_count.load(Ordering::Relaxed) as usize,
            audio_track_names: self.audio_track_names.clone(),
            playing: self.playing.load(Ordering::Acquire),
            ended: self.ended.load(Ordering::Acquire),
            hardware_accel: self.hardware_accel.load(Ordering::Relaxed),
            is_hdr10: self.is_hdr10.load(Ordering::Relaxed),
            frame_counter: self.frame_counter.load(Ordering::Acquire),
            last_error: self.last_error.lock().clone(),
        }
    }
}

/// Wrapper allowing COM interfaces protected by `ID3D11Multithread` to move into the player MTA thread.
struct SendD3DContext {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}
unsafe impl Send for SendD3DContext {}

struct SendSrv(ID3D11ShaderResourceView);
unsafe impl Send for SendSrv {}
unsafe impl Sync for SendSrv {}

/// Active playback session for a single MP4 clip.
pub struct PlayerSession {
    path: PathBuf,
    audio_controls: SharedPlayerAudioControls,
    cmd_tx: Option<Sender<PlayerCommand>>,
    shared: Arc<PlayerSharedState>,
    worker: Option<JoinHandle<()>>,
}

/// Non-blocking in-flight `PlayerSession` opener so clicking a clip switches to the player UI
/// immediately (<16 ms) while Media Foundation & NVDEC open the file and decode frame 0 in the
/// background.
pub struct PendingPlayerOpen {
    path: PathBuf,
    audio_controls: SharedPlayerAudioControls,
    cmd_tx: Option<Sender<PlayerCommand>>,
    init_rx: Receiver<Result<Arc<PlayerSharedState>, String>>,
    worker: Option<JoinHandle<()>>,
}

impl PendingPlayerOpen {
    pub fn start(
        path: PathBuf,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        wake_hwnd: Option<HWND>,
        auto_play: bool,
    ) -> Result<Self, String> {
        let d3d_send = SendD3DContext {
            device: device.clone(),
            context: context.clone(),
        };
        let wake_raw = wake_hwnd.map(|h| h.0 as isize).unwrap_or(0);
        let audio_controls = Arc::new(PlayerAudioControls::new());
        let controls_clone = Arc::clone(&audio_controls);
        let (cmd_tx, cmd_rx) = bounded::<PlayerCommand>(64);
        let (init_tx, init_rx) = bounded::<Result<Arc<PlayerSharedState>, String>>(1);
        let thread_path = path.clone();

        let worker = thread::Builder::new()
            .name("shadowrs-player-mta".into())
            .spawn(move || {
                player_worker_main(
                    thread_path,
                    d3d_send,
                    wake_raw,
                    auto_play,
                    controls_clone,
                    cmd_rx,
                    init_tx,
                );
            })
            .map_err(|e| format!("Не удалось запустить поток плеера: {e}"))?;

        Ok(Self {
            path,
            audio_controls,
            cmd_tx: Some(cmd_tx),
            init_rx,
            worker: Some(worker),
        })
    }

    /// Non-blocking poll; returns `Some(Ok(session))` or `Some(Err(msg))` once open finishes.
    pub fn try_complete(&mut self) -> Option<Result<PlayerSession, String>> {
        match self.init_rx.try_recv() {
            Ok(Ok(shared)) => Some(Ok(PlayerSession {
                path: self.path.clone(),
                audio_controls: Arc::clone(&self.audio_controls),
                cmd_tx: self.cmd_tx.take(),
                shared,
                worker: self.worker.take(),
            })),
            Ok(Err(err)) => {
                if let Some(h) = self.worker.take() {
                    let _ = h.join();
                }
                self.cmd_tx = None;
                Some(Err(err))
            }
            Err(crossbeam_channel::TryRecvError::Empty) => None,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                if let Some(h) = self.worker.take() {
                    let _ = h.join();
                }
                self.cmd_tx = None;
                Some(Err("Поток плеера завершился при открытии клипа".to_string()))
            }
        }
    }

    /// Blocks until open finishes (used by synchronous `PlayerSession::open`).
    pub fn wait_blocking(mut self) -> Result<PlayerSession, String> {
        match self.init_rx.recv() {
            Ok(Ok(shared)) => Ok(PlayerSession {
                path: self.path.clone(),
                audio_controls: Arc::clone(&self.audio_controls),
                cmd_tx: self.cmd_tx.take(),
                shared,
                worker: self.worker.take(),
            }),
            Ok(Err(err)) => {
                if let Some(h) = self.worker.take() {
                    let _ = h.join();
                }
                self.cmd_tx = None;
                Err(err)
            }
            Err(_) => {
                if let Some(h) = self.worker.take() {
                    let _ = h.join();
                }
                self.cmd_tx = None;
                Err("Поток плеера завершился при открытии клипа".to_string())
            }
        }
    }

    pub fn cancel(mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(PlayerCommand::Stop);
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for PendingPlayerOpen {
    fn drop(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(PlayerCommand::Stop);
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl PlayerSession {
    pub fn open(
        path: PathBuf,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        wake_hwnd: Option<HWND>,
        auto_play: bool,
    ) -> Result<Self, String> {
        PendingPlayerOpen::start(path, device, context, wake_hwnd, auto_play)?.wait_blocking()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn video_srv(&self) -> ID3D11ShaderResourceView {
        self.shared.live_srv.lock().1 .0.clone()
    }

    pub fn latest_video_srv(&self) -> (u64, ID3D11ShaderResourceView) {
        let guard = self.shared.live_srv.lock();
        (guard.0, guard.1 .0.clone())
    }

    pub fn audio_controls(&self) -> &SharedPlayerAudioControls {
        &self.audio_controls
    }

    pub fn snapshot(&self) -> PlayerSnapshot {
        self.shared.snapshot()
    }

    pub fn send(&self, cmd: PlayerCommand) {
        if let Some(ref tx) = self.cmd_tx {
            let _ = tx.try_send(cmd);
        }
    }

    pub fn play(&self) {
        self.send(PlayerCommand::Play);
    }

    pub fn pause(&self) {
        self.send(PlayerCommand::Pause);
    }

    pub fn toggle_play(&self) {
        self.send(PlayerCommand::TogglePlay);
    }

    pub fn seek(&self, pos_100ns: i64) {
        self.send(PlayerCommand::Seek(pos_100ns));
    }

    pub fn step_frames(&self, delta: i32) {
        self.send(PlayerCommand::StepFrames(delta));
    }

    pub fn close(mut self) {
        self.shutdown_blocking();
    }

    fn shutdown_blocking(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(PlayerCommand::Stop);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PlayerSession {
    fn drop(&mut self) {
        self.shutdown_blocking();
    }
}

fn wake_ui(wake_raw: isize) {
    if wake_raw != 0 {
        let hwnd = HWND(wake_raw as *mut core::ffi::c_void);
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_HOTKEY_WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

struct PlaybackClock {
    origin_instant: Instant,
    origin_pts_100ns: i64,
    anchored: bool,
}

impl PlaybackClock {
    fn new(initial_pts: i64) -> Self {
        Self {
            origin_instant: Instant::now(),
            origin_pts_100ns: initial_pts,
            anchored: false,
        }
    }

    fn anchor(&mut self, pts_100ns: i64) {
        self.origin_instant = Instant::now();
        self.origin_pts_100ns = pts_100ns;
        self.anchored = true;
    }

    fn now_pts_100ns(&self) -> i64 {
        let elapsed_100ns = (self.origin_instant.elapsed().as_nanos() / 100) as i64;
        self.origin_pts_100ns.saturating_add(elapsed_100ns)
    }
}

fn player_worker_main(
    path: PathBuf,
    d3d: SendD3DContext,
    wake_raw: isize,
    auto_play: bool,
    controls: SharedPlayerAudioControls,
    cmd_rx: Receiver<PlayerCommand>,
    init_tx: Sender<Result<Arc<PlayerSharedState>, String>>,
) {
    let _com = match ComGuard::mta() {
        Ok(g) => g,
        Err(err) => {
            let _ = init_tx.send(Err(format!("Ошибка инициализации COM для плеера: {err}")));
            return;
        }
    };

    let mut decoder = match MfVideoDecoder::open(&path, &d3d.device, &d3d.context) {
        Ok(dec) => dec,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    // Decode & present frame 0 BEFORE exporting `video_srv()` so DXGI pixel format matches NVDEC.
    let mut first_pts = 0i64;
    let mut decoded_first = false;
    for _ in 0..32 {
        match decoder.read_next_video_sample() {
            Ok(VideoReadResult::Frame(frame)) => {
                let _ = decoder.present_video_sample(&frame);
                first_pts = frame.pts_100ns;
                decoded_first = true;
                break;
            }
            Ok(VideoReadResult::NoData) => continue,
            _ => break,
        }
    }

    let srv_ver = decoder.srv_version();
    let shared = Arc::new(PlayerSharedState::from_info(
        decoder.info(),
        srv_ver,
        SendSrv(decoder.video_srv()),
    ));
    if decoded_first {
        shared.position_100ns.store(first_pts, Ordering::Release);
        shared.frame_counter.fetch_add(1, Ordering::AcqRel);
    }
    let frame_dur_100ns = decoder.info().frame_duration_100ns().max(1);

    if auto_play {
        shared.playing.store(true, Ordering::Release);
    }

    // Report ready to the UI thread IMMEDIATELY after frame 0 is decoded (without flushing
    // decoders via `seek(0)` or blocking on WASAPI endpoint init while paused!).
    if init_tx.send(Ok(Arc::clone(&shared))).is_err() {
        return;
    }
    wake_ui(wake_raw);

    // Initialize WASAPI render endpoint in the background AFTER frame 0 is already on screen!
    let mut audio_out = match WasapiAudioOut::open_default() {
        Ok(out) => Some(out),
        Err(err) => {
            crate::log_warn!(
                Subsystem::AudioSys,
                "Player WASAPI render open failed ({err}); continuing video-only playback"
            );
            None
        }
    };

    let mut playing = auto_play;
    let mut clock = PlaybackClock::new(first_pts);
    let mut current_pts: i64 = first_pts;
    let mut consecutive_drops: u32 = 0;

    let track_count = decoder.info().audio_stream_indices.len();
    let mut audio_tracks: Vec<AudioTrackQueue> =
        (0..track_count).map(|_| AudioTrackQueue::default()).collect();
    let mut running = true;

    while running {
        // Drain pending UI commands immediately before decoding the next frame.
        let mut cmd_interrupted = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            cmd_interrupted = true;
            if !handle_player_cmd(
                cmd,
                &mut decoder,
                &mut audio_out,
                &shared,
                &mut playing,
                &mut current_pts,
                &mut clock,
                &mut audio_tracks,
                &mut consecutive_drops,
                frame_dur_100ns,
                wake_raw,
            ) {
                running = false;
                break;
            }
        }
        if !running {
            break;
        }
        if cmd_interrupted && !playing {
            continue;
        }

        if !playing {
            // 0% CPU while paused: sleep until next user command.
            match cmd_rx.recv() {
                Ok(cmd) => {
                    if !handle_player_cmd(
                        cmd,
                        &mut decoder,
                        &mut audio_out,
                        &shared,
                        &mut playing,
                        &mut current_pts,
                        &mut clock,
                        &mut audio_tracks,
                        &mut consecutive_drops,
                        frame_dur_100ns,
                        wake_raw,
                    ) {
                        break;
                    }
                }
                Err(_) => break,
            }
            continue;
        }

        // Top up audio tracks to ~180 ms ahead of the current playback clock & feed WASAPI.
        let now_pts = if clock.anchored {
            clock.now_pts_100ns()
        } else {
            current_pts
        };
        if audio_out.is_some() && !audio_tracks.is_empty() {
            top_up_audio_tracks(&mut decoder, &mut audio_tracks, now_pts, 16);
            drain_audio_to_wasapi(&mut audio_out, &mut audio_tracks, now_pts, &controls);
        }

        // Read strictly the next video sample without overwriting the live screen texture yet.
        match decoder.read_next_video_sample() {
            Ok(VideoReadResult::Frame(frame)) => {
                if !clock.anchored {
                    clock.anchor(frame.pts_100ns);
                    current_pts = frame.pts_100ns;
                    consecutive_drops = 0;
                    if audio_out.is_some() && !audio_tracks.is_empty() {
                        top_up_audio_tracks(&mut decoder, &mut audio_tracks, frame.pts_100ns, 24);
                        drain_audio_to_wasapi(
                            &mut audio_out,
                            &mut audio_tracks,
                            frame.pts_100ns,
                            &controls,
                        );
                    }
                }

                let decision = decide_video_pacing(
                    frame.pts_100ns,
                    current_pts,
                    clock.now_pts_100ns(),
                    consecutive_drops,
                );

                let mut present_frame = true;
                match decision {
                    PacingDecision::Wait(_) => {
                        consecutive_drops = 0;
                        while playing {
                            let cur_clock_pts = clock.now_pts_100ns();
                            if audio_out.is_some() && !audio_tracks.is_empty() {
                                top_up_audio_tracks(
                                    &mut decoder,
                                    &mut audio_tracks,
                                    cur_clock_pts,
                                    8,
                                );
                                drain_audio_to_wasapi(
                                    &mut audio_out,
                                    &mut audio_tracks,
                                    cur_clock_pts,
                                    &controls,
                                );
                            }

                            let remaining_100ns = frame.pts_100ns - clock.now_pts_100ns();
                            if remaining_100ns <= 10_000 {
                                // Within 1 ms of exact presentation time -> present now!
                                break;
                            }
                            let wait = Duration::from_nanos((remaining_100ns as u64) * 100)
                                .min(Duration::from_millis(4));
                            match cmd_rx.recv_timeout(wait) {
                                Ok(cmd) => {
                                    present_frame = false;
                                    if !handle_player_cmd(
                                        cmd,
                                        &mut decoder,
                                        &mut audio_out,
                                        &shared,
                                        &mut playing,
                                        &mut current_pts,
                                        &mut clock,
                                        &mut audio_tracks,
                                        &mut consecutive_drops,
                                        frame_dur_100ns,
                                        wake_raw,
                                    ) {
                                        running = false;
                                    }
                                    break;
                                }
                                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                                    present_frame = false;
                                    running = false;
                                    break;
                                }
                            }
                        }
                    }
                    PacingDecision::PresentNow => {
                        consecutive_drops = 0;
                    }
                    PacingDecision::DropLate => {
                        // Skip GPU copy & UI wake for late frame so we catch up smoothly instead
                        // of flashing frames at fast-forward speed.
                        consecutive_drops = consecutive_drops.saturating_add(1);
                        current_pts = frame.pts_100ns;
                        present_frame = false;
                    }
                    PacingDecision::ReanchorAndPresent => {
                        // Re-anchor cleanly to 1.0x speed after a big stall or timestamp jump.
                        clock.anchor(frame.pts_100ns);
                        consecutive_drops = 0;
                    }
                }

                if !running {
                    break;
                }

                if playing && present_frame {
                    if let Err(err) = decoder.present_video_sample(&frame) {
                        crate::log_warn!(Subsystem::Ui, "Player frame present failed: {err}");
                    } else {
                        shared.sync_srv_if_changed(decoder.srv_version(), &decoder.video_srv());
                        current_pts = frame.pts_100ns;
                        shared.position_100ns.store(frame.pts_100ns, Ordering::Release);
                        let cur_dur = shared.duration_100ns.load(Ordering::Acquire);
                        if frame.pts_100ns > cur_dur {
                            shared.duration_100ns.store(frame.pts_100ns, Ordering::Release);
                        }
                        shared.frame_counter.fetch_add(1, Ordering::AcqRel);
                        wake_ui(wake_raw);
                    }
                }
            }
            Ok(VideoReadResult::NoData) => {}
            Ok(VideoReadResult::EndOfStream) => {
                playing = false;
                shared.playing.store(false, Ordering::Release);
                shared.ended.store(true, Ordering::Release);
                if let Some(ref mut out) = audio_out {
                    out.flush();
                }
                for q in &mut audio_tracks {
                    q.clear();
                }
                wake_ui(wake_raw);
            }
            Err(err) => {
                crate::log_warn!(Subsystem::Ui, "Player decode error: {err}");
                *shared.last_error.lock() = Some(err);
                playing = false;
                shared.playing.store(false, Ordering::Release);
                wake_ui(wake_raw);
            }
        }
    }

    drop(audio_out);
    drop(decoder);
}

#[allow(clippy::too_many_arguments)]
fn handle_player_cmd(
    cmd: PlayerCommand,
    decoder: &mut MfVideoDecoder,
    audio_out: &mut Option<WasapiAudioOut>,
    shared: &Arc<PlayerSharedState>,
    playing: &mut bool,
    current_pts: &mut i64,
    clock: &mut PlaybackClock,
    audio_tracks: &mut [AudioTrackQueue],
    consecutive_drops: &mut u32,
    frame_dur_100ns: i64,
    wake_raw: isize,
) -> bool {
    match cmd {
        PlayerCommand::Stop => return false,
        PlayerCommand::Play => {
            *consecutive_drops = 0;
            if shared.ended.swap(false, Ordering::AcqRel) {
                let _ = decoder.seek(0);
                *current_pts = 0;
                shared.position_100ns.store(0, Ordering::Release);
                for q in audio_tracks.iter_mut() {
                    q.clear();
                }
                if let Some(ref mut out) = audio_out {
                    out.flush();
                }
                clock.anchored = false;
            } else {
                // Re-anchor cleanly to the exact current frame PTS on resume.
                clock.anchor(*current_pts);
            }
            *playing = true;
            shared.playing.store(true, Ordering::Release);
            wake_ui(wake_raw);
        }
        PlayerCommand::Pause => {
            *playing = false;
            *consecutive_drops = 0;
            shared.playing.store(false, Ordering::Release);
            if let Some(ref mut out) = audio_out {
                out.flush();
            }
            wake_ui(wake_raw);
        }
        PlayerCommand::TogglePlay => {
            if *playing {
                return handle_player_cmd(
                    PlayerCommand::Pause,
                    decoder,
                    audio_out,
                    shared,
                    playing,
                    current_pts,
                    clock,
                    audio_tracks,
                    consecutive_drops,
                    frame_dur_100ns,
                    wake_raw,
                );
            } else {
                return handle_player_cmd(
                    PlayerCommand::Play,
                    decoder,
                    audio_out,
                    shared,
                    playing,
                    current_pts,
                    clock,
                    audio_tracks,
                    consecutive_drops,
                    frame_dur_100ns,
                    wake_raw,
                );
            }
        }
        PlayerCommand::Seek(target_100ns) => {
            *consecutive_drops = 0;
            let dur = shared.duration_100ns.load(Ordering::Acquire);
            let clamped = if dur > 0 {
                target_100ns.clamp(0, dur)
            } else {
                target_100ns.max(0)
            };
            for q in audio_tracks.iter_mut() {
                q.clear();
            }
            if let Some(ref mut out) = audio_out {
                out.flush();
            }
            shared.ended.store(false, Ordering::Release);

            if let Err(err) = decoder.seek(clamped) {
                *shared.last_error.lock() = Some(err);
            } else {
                // Decode up to the exact target frame without wasting GPU copies on skipped GOP frames.
                let mut landed_frame = None;
                let mut landed = clamped;
                for _ in 0..SEEK_MAX_DECODE_FRAMES {
                    match decoder.read_next_video_sample() {
                        Ok(VideoReadResult::Frame(frame)) => {
                            let pts = frame.pts_100ns;
                            landed = pts;
                            landed_frame = Some(frame);
                            if pts + (frame_dur_100ns / 2) >= clamped {
                                break;
                            }
                        }
                        Ok(VideoReadResult::NoData) => continue,
                        _ => break,
                    }
                }
                if let Some(frame) = landed_frame {
                    let _ = decoder.present_video_sample(&frame);
                }
                shared.sync_srv_if_changed(decoder.srv_version(), &decoder.video_srv());
                *current_pts = landed;
                clock.anchor(landed);
                shared.position_100ns.store(landed, Ordering::Release);
                shared.frame_counter.fetch_add(1, Ordering::AcqRel);

                // Pre-align every audio track to `landed`, discarding stale GOP audio before `landed`
                // (512 AAC frames covers up to ~10.9 seconds of pre-seek GOP audio).
                if audio_out.is_some() && !audio_tracks.is_empty() {
                    top_up_audio_tracks(decoder, audio_tracks, landed, 512);
                }
            }
            wake_ui(wake_raw);
        }
        PlayerCommand::StepFrames(delta) => {
            *playing = false;
            *consecutive_drops = 0;
            shared.playing.store(false, Ordering::Release);
            shared.ended.store(false, Ordering::Release);
            if let Some(ref mut out) = audio_out {
                out.flush();
            }
            for q in audio_tracks.iter_mut() {
                q.clear();
            }

            if delta > 0 {
                let mut landed = *current_pts;
                let mut last_frame = None;
                for _ in 0..delta.min(60) {
                    loop {
                        match decoder.read_next_video_sample() {
                            Ok(VideoReadResult::Frame(frame)) => {
                                landed = frame.pts_100ns;
                                last_frame = Some(frame);
                                break;
                            }
                            Ok(VideoReadResult::NoData) => continue,
                            _ => break,
                        }
                    }
                }
                if let Some(frame) = last_frame {
                    let _ = decoder.present_video_sample(&frame);
                }
                shared.sync_srv_if_changed(decoder.srv_version(), &decoder.video_srv());
                *current_pts = landed;
                clock.anchor(landed);
                shared.position_100ns.store(landed, Ordering::Release);
                shared.frame_counter.fetch_add(1, Ordering::AcqRel);
                wake_ui(wake_raw);
            } else if delta < 0 {
                let target = (*current_pts)
                    .saturating_add((delta as i64).saturating_mul(frame_dur_100ns))
                    .max(0);
                return handle_player_cmd(
                    PlayerCommand::Seek(target),
                    decoder,
                    audio_out,
                    shared,
                    playing,
                    current_pts,
                    clock,
                    audio_tracks,
                    consecutive_drops,
                    frame_dur_100ns,
                    wake_raw,
                );
            }
        }
    }
    true
}

/// Tops up every active audio track independently until its buffered tail reaches
/// `clock_pts_100ns + AUDIO_LOOKAHEAD_100NS`, automatically trimming any stale pre-seek samples.
fn top_up_audio_tracks(
    decoder: &mut MfVideoDecoder,
    audio_tracks: &mut [AudioTrackQueue],
    clock_pts_100ns: i64,
    max_reads_per_track: usize,
) {
    let target_tail = clock_pts_100ns.saturating_add(AUDIO_LOOKAHEAD_100NS);
    let min_keep_pts = clock_pts_100ns.saturating_sub(400_000); // keep up to 40 ms back

    for (slot, track) in audio_tracks.iter_mut().enumerate() {
        if track.eos {
            continue;
        }
        track.trim_lagging_behind(clock_pts_100ns);
        for _ in 0..max_reads_per_track {
            if track.tail_pts_100ns().is_some_and(|t| t >= target_tail) {
                break;
            }
            if track.samples.len() >= AUDIO_QUEUE_MAX_SAMPLES / 2 {
                break;
            }
            match decoder.read_next_audio_track(slot) {
                Ok(AudioReadResult::Chunk {
                    pts_100ns,
                    samples_48k_stereo,
                    ..
                }) => {
                    track.push_aligned(pts_100ns, &samples_48k_stereo, min_keep_pts);
                }
                Ok(AudioReadResult::NoData) => continue,
                Ok(AudioReadResult::EndOfStream) => {
                    track.eos = true;
                    break;
                }
                Err(_) => {
                    track.eos = true;
                    break;
                }
            }
        }
    }
}

fn drain_audio_to_wasapi(
    audio_out: &mut Option<WasapiAudioOut>,
    audio_tracks: &mut [AudioTrackQueue],
    clock_pts_100ns: i64,
    controls: &SharedPlayerAudioControls,
) {
    let Some(ref out) = audio_out else {
        for q in audio_tracks.iter_mut() {
            q.samples.clear();
        }
        return;
    };

    for q in audio_tracks.iter_mut() {
        q.trim_lagging_behind(clock_pts_100ns);
    }

    // Never play audio ahead of the video clock (e.g. after pause/resume or late-starting audio).
    let earliest_front = audio_tracks
        .iter()
        .filter_map(|q| {
            if q.samples.is_empty() {
                None
            } else {
                q.front_pts_100ns
            }
        })
        .min();
    if let Some(front) = earliest_front {
        if front > clock_pts_100ns.saturating_add(500_000) {
            return;
        }
    }

    let max_avail = audio_tracks
        .iter()
        .map(|q| q.samples.len())
        .max()
        .unwrap_or(0);
    if max_avail < 2 {
        return;
    }

    // Keep all non-EOS tracks sample-locked so one track never drains ahead of the others.
    let min_non_eos = audio_tracks
        .iter()
        .filter(|q| !q.eos)
        .map(|q| q.samples.len())
        .min()
        .unwrap_or(max_avail);

    let take_limit = if min_non_eos >= 2 {
        min_non_eos
    } else if max_avail >= AUDIO_CHUNK_FRAMES * 8 {
        // Fallback if a non-EOS track genuinely has a silence gap >80ms.
        max_avail
    } else {
        return;
    };

    let take = take_limit.min(AUDIO_CHUNK_FRAMES * 2) & !1;
    if take == 0 {
        return;
    }

    let bufs: Vec<Vec<f32>> = audio_tracks
        .iter()
        .map(|q| q.samples.iter().take(q.samples.len().min(take)).copied().collect())
        .collect();
    let slices: Vec<&[f32]> = bufs.iter().map(Vec::as_slice).collect();
    let volumes: Vec<f32> = (0..audio_tracks.len())
        .map(|i| controls.track_volume(i))
        .collect();
    let muted_flags: Vec<bool> = (0..audio_tracks.len())
        .map(|i| controls.is_track_muted(i))
        .collect();

    let mixed = mix_multi_stereo_f32(
        &slices,
        &volumes,
        &muted_flags,
        controls.master_volume(),
        controls.is_muted(),
    );

    if let Ok(consumed) = out.write_48k_stereo(&mixed) {
        for q in audio_tracks.iter_mut() {
            q.consume_floats(consumed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_pacing_prevents_fast_forward_bursts_and_reanchors_on_discontinuities() {
        // Early frame -> wait exact delta.
        assert_eq!(
            decide_video_pacing(1_000_000, 875_000, 875_000, 0),
            PacingDecision::Wait(125_000)
        );
        // Slightly late (-30 ms) -> present immediately without dropping.
        assert_eq!(
            decide_video_pacing(1_000_000, 875_000, 1_300_000, 0),
            PacingDecision::PresentNow
        );
        // Transient decode hiccup (-180 ms late) -> drop stale frame instead of fast-forwarding.
        assert_eq!(
            decide_video_pacing(1_000_000, 875_000, 2_800_000, 0),
            PacingDecision::DropLate
        );
        // After 4 consecutive drops -> re-anchor clock cleanly to 1.0x speed.
        assert_eq!(
            decide_video_pacing(1_500_000, 1_375_000, 3_300_000, 4),
            PacingDecision::ReanchorAndPresent
        );
        // Large stall (> 500 ms late) -> re-anchor cleanly instead of playing 30 frames at 10x speed.
        assert_eq!(
            decide_video_pacing(1_000_000, 875_000, 8_000_000, 0),
            PacingDecision::ReanchorAndPresent
        );
        // Large backwards timestamp jump -> re-anchor cleanly.
        assert_eq!(
            decide_video_pacing(100_000, 5_000_000, 5_000_000, 0),
            PacingDecision::ReanchorAndPresent
        );
    }

    #[test]
    fn audio_track_queue_trims_pre_seek_samples_accurately() {
        let mut q = AudioTrackQueue::default();
        // 100 ms of 48 kHz stereo audio = 4800 frames = 9600 floats starting at t = 1.000 s.
        let chunk = vec![0.25f32; 4800 * 2];
        // Seek landed at t = 1.050 s -> first 50 ms (2400 frames = 4800 floats) must be trimmed!
        q.push_aligned(10_000_000, &chunk, 10_500_000);
        assert_eq!(q.samples.len(), 2400 * 2);
        assert_eq!(q.front_pts_100ns, Some(10_500_000));

        // Completely pre-seek chunk (ends at 1.040 s < 1.050 s) -> discarded completely.
        let mut q2 = AudioTrackQueue::default();
        let old = vec![0.5f32; 1920 * 2]; // 40 ms
        q2.push_aligned(10_000_000, &old, 10_500_000);
        assert!(q2.samples.is_empty());
        assert_eq!(q2.front_pts_100ns, None);
    }
}

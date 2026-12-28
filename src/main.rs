#![windows_subsystem = "windows"]

//! ShadowRS entry point (native Win32 + D3D11 + egui overlay shell).
//!
//! Built with `windows_subsystem = "windows"` so ShadowRS launches cleanly with zero
//! console window and stays alive independently in the system tray even after any launcher
//! terminal closes. Explicit CLI diagnostic modes attach to the parent console on demand.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};

use shadowrs::capture::audio::{list_audio_endpoints, AudioSourceKind};
use shadowrs::capture::{create_shared_d3d11_device, enumerate_monitors, CaptureState};
use shadowrs::clips::cleanup_stale_part_files;
use shadowrs::clock::QpcClock;
use shadowrs::config::{
    compute_auto_bitrate_kbps, compute_auto_replay_ram_mb, default_config_path, Config,
    ConfigLoadStatus, HdrMode, VideoCodec,
};
use shadowrs::encode::mp4_mux::parse_top_level_boxes;
use shadowrs::encode::mp4_trim::{export_for_discord, lossless_trim_mp4, DiscordPreset};
use shadowrs::engine::ReplayEngine;
use shadowrs::logging::{self, Subsystem};
use shadowrs::platform::com::ComGuard;
use shadowrs::platform::single_instance::{
    acquire_default, notify_existing_instance, InstanceLock, INSTANCE_WINDOW_CLASS,
};
use shadowrs::player::PlayerSession;
use shadowrs::ui::OverlayApp;
use shadowrs::{log_error, log_info, log_warn};

#[derive(Debug, Default)]
struct CliOptions {
    background: bool,
    diagnostics: bool,
    duration_ms: Option<u32>,
    capture_smoke: Option<(VideoCodec, PathBuf)>,
    player_smoke: Option<(PathBuf, PathBuf)>,
    hdr_smoke: Option<PathBuf>,
    show_help: bool,
    show_version: bool,
}

fn parse_cli() -> Result<CliOptions, String> {
    let mut opts = CliOptions::default();
    let mut args = std::env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--background" => opts.background = true,
            "--diagnostics" => opts.diagnostics = true,
            "--help" | "-h" => opts.show_help = true,
            "--version" | "-V" => opts.show_version = true,
            "--capture-smoke" => {
                let codec_str = args.next().ok_or_else(|| {
                    "--capture-smoke requires <av1|hevc|h264> <output_path>".to_string()
                })?;
                let path_str = args.next().ok_or_else(|| {
                    "--capture-smoke requires <av1|hevc|h264> <output_path>".to_string()
                })?;
                let codec = match codec_str.to_ascii_lowercase().as_str() {
                    "av1" => VideoCodec::Av1,
                    "hevc" | "h265" => VideoCodec::Hevc,
                    "h264" | "avc" => VideoCodec::H264,
                    other => {
                        return Err(format!(
                            "unknown --capture-smoke codec '{other}' (expected av1, hevc, or h264)"
                        ))
                    }
                };
                opts.capture_smoke = Some((codec, PathBuf::from(path_str)));
            }
            "--player-smoke" => {
                let in_str = args.next().ok_or_else(|| {
                    "--player-smoke requires <input_mp4> <output_dir>".to_string()
                })?;
                let out_dir = args.next().ok_or_else(|| {
                    "--player-smoke requires <input_mp4> <output_dir>".to_string()
                })?;
                opts.player_smoke = Some((PathBuf::from(in_str), PathBuf::from(out_dir)));
            }
            "--hdr-smoke" => {
                let out_dir = args
                    .next()
                    .ok_or_else(|| "--hdr-smoke requires <output_dir>".to_string())?;
                opts.hdr_smoke = Some(PathBuf::from(out_dir));
            }
            "--duration-ms" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--duration-ms requires a positive integer value".to_string())?;
                let ms: u32 = raw
                    .parse()
                    .map_err(|_| format!("invalid --duration-ms value: '{raw}'"))?;
                if ms == 0 {
                    return Err("--duration-ms must be greater than 0".to_string());
                }
                opts.duration_ms = Some(ms);
            }
            other => return Err(format!("unknown argument: '{other}' (use --help)")),
        }
    }

    Ok(opts)
}

fn print_help() {
    println!(
        "ShadowRS v{}\n\
         Native Windows 11 Instant Replay & overlay (Win32 + D3D11 + egui)\n\n\
         Usage:\n\
         \tshadowrs.exe [OPTIONS]\n\n\
         Options:\n\
         \t--background         Start hidden in system tray (0% CPU/GPU until Alt+Z)\n\
         \t--diagnostics        Probe QPC, D3D11, and WASAPI endpoints then exit\n\
         \t--duration-ms <MS>   Exit cleanly after <MS> milliseconds (smoke test helper)\n\
         \t-V, --version        Print version\n\
         \t-h, --help           Print this help message",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() -> ExitCode {
    let opts = match parse_cli() {
        Ok(o) => o,
        Err(msg) => {
            attach_parent_console_for_cli();
            eprintln!("shadowrs: {msg}");
            return ExitCode::from(2);
        }
    };

    let is_cli_mode = opts.show_help
        || opts.show_version
        || opts.diagnostics
        || opts.capture_smoke.is_some()
        || opts.player_smoke.is_some()
        || opts.hdr_smoke.is_some();
    if is_cli_mode {
        attach_parent_console_for_cli();
    }

    if opts.show_help {
        print_help();
        return ExitCode::SUCCESS;
    }
    if opts.show_version {
        println!("shadowrs {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    // 1. Enforce single-instance before touching user state or creating windows.
    let _instance_guard = match acquire_default() {
        Ok(InstanceLock::Primary(guard)) => guard,
        Ok(InstanceLock::AlreadyRunning) => {
            let notified = notify_existing_instance(INSTANCE_WINDOW_CLASS);
            if !opts.background {
                println!(
                    "ShadowRS is already running (existing instance notified: {notified}). Exiting."
                );
            }
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("shadowrs: failed to acquire single-instance mutex: {err}");
            return ExitCode::FAILURE;
        }
    };

    // 2. Initialize logging and main-thread COM STA apartment.
    let log_path = logging::init(None);
    let _com_sta = match ComGuard::sta() {
        Ok(guard) => guard,
        Err(err) => {
            log_error!(Subsystem::Platform, "Main thread COM STA init failed: {err}");
            eprintln!("shadowrs: {err}");
            return ExitCode::FAILURE;
        }
    };

    log_info!(
        Subsystem::App,
        "ShadowRS v{} starting (background={}, log='{}')",
        env!("CARGO_PKG_VERSION"),
        opts.background,
        log_path.display()
    );

    // 3. Load and validate configuration.
    let cfg_path = default_config_path();
    let config = match Config::load_from_path(&cfg_path) {
        Ok(outcome) => {
            match outcome.status {
                ConfigLoadStatus::Loaded => {
                    log_info!(Subsystem::Config, "Loaded config from '{}'", cfg_path.display());
                    if outcome.migrated {
                        if let Err(err) = outcome.config.save_to_path(&cfg_path) {
                            log_warn!(
                                Subsystem::Config,
                                "Could not persist migrated config to '{}': {err}",
                                cfg_path.display()
                            );
                        } else {
                            log_info!(
                                Subsystem::Config,
                                "Persisted migrated config (v{}) to '{}'",
                                outcome.config.schema_version,
                                cfg_path.display()
                            );
                        }
                    }
                }
                ConfigLoadStatus::CreatedDefault => {
                    log_info!(
                        Subsystem::Config,
                        "No existing config at '{}'; creating default config",
                        cfg_path.display()
                    );
                    if let Err(err) = outcome.config.save_to_path(&cfg_path) {
                        log_warn!(
                            Subsystem::Config,
                            "Could not persist initial default config to '{}': {err}",
                            cfg_path.display()
                        );
                    }
                }
                ConfigLoadStatus::CorruptedBackedUp {
                    backup_path,
                    parse_error,
                } => {
                    log_warn!(
                        Subsystem::Config,
                        "Corrupted config backed up to '{}': {}",
                        backup_path.display(),
                        parse_error
                    );
                }
            }
            outcome.config
        }
        Err(err) => {
            log_error!(Subsystem::Config, "Failed to load config: {err}");
            Config::default()
        }
    };

    // 4. Ensure clips output folder exists and clean up orphaned .part files from any previous crash.
    if let Err(err) = std::fs::create_dir_all(&config.output_dir) {
        log_warn!(
            Subsystem::Clips,
            "Could not create clips folder '{}': {err}",
            config.output_dir.display()
        );
    }
    let stale_parts = cleanup_stale_part_files(&config.output_dir);
    if stale_parts > 0 {
        log_info!(
            Subsystem::Clips,
            "Cleaned up {stale_parts} stale .part file(s) in '{}'",
            config.output_dir.display()
        );
    }

    // 5. Initialize unified QPC clock.
    let clock = match QpcClock::new() {
        Ok(c) => c,
        Err(err) => {
            log_error!(Subsystem::App, "QPC clock init failed: {err}");
            eprintln!("shadowrs: {err}");
            return ExitCode::FAILURE;
        }
    };

    if opts.diagnostics {
        run_diagnostics(&config, &clock);
        return ExitCode::SUCCESS;
    }

    if let Some((codec, out_path)) = opts.capture_smoke {
        return run_capture_smoke(config, clock, codec, out_path);
    }

    if let Some((input_mp4, out_dir)) = opts.player_smoke {
        return run_player_smoke(input_mp4, out_dir);
    }

    if let Some(out_dir) = opts.hdr_smoke {
        return run_hdr_smoke(config, clock, out_dir);
    }

    // 6. Launch native Win32 + D3D11 + egui overlay, toast, tray, and gallery shell.
    let start_visible = !opts.background;
    let mut app = match OverlayApp::new(config, cfg_path, clock, start_visible) {
        Ok(a) => a,
        Err(err) => {
            log_error!(Subsystem::Ui, "OverlayApp initialization failed: {err}");
            eprintln!("shadowrs: {err}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = app.run(opts.duration_ms) {
        log_error!(Subsystem::Ui, "OverlayApp loop exited with error: {err}");
        eprintln!("shadowrs: {err}");
        return ExitCode::FAILURE;
    }

    log_info!(Subsystem::App, "ShadowRS shut down cleanly");
    ExitCode::SUCCESS
}

fn attach_parent_console_for_cli() {
    // SAFETY: Best-effort attachment for explicit CLI flags (--help/--diagnostics/--*-smoke).
    // Regular GUI/tray runs never call this, so closing any launcher terminal never affects ShadowRS.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

fn run_diagnostics(config: &Config, clock: &QpcClock) {
    println!("ShadowRS v{} diagnostics", env!("CARGO_PKG_VERSION"));
    println!("  QPC frequency : {} Hz", clock.frequency());
    println!("  Output dir    : {}", config.output_dir.display());
    let monitors = enumerate_monitors();
    let (src_w, src_h) = monitors
        .first()
        .map(|m| (m.width, m.height))
        .unwrap_or((1920, 1080));
    let (out_w, out_h) = config.record_resolution.resolve_dimensions(src_w, src_h);
    let auto_bitrate = compute_auto_bitrate_kbps(out_w, out_h, config.fps, config.codec);
    let auto_ram = compute_auto_replay_ram_mb(
        out_w,
        out_h,
        config.fps,
        config.codec,
        config.replay_duration_secs,
    );
    println!(
        "  Default codec : {:?} ({}x{} @ {} fps, auto {} kbps, {} s buffer, auto {} MiB cap)",
        config.codec,
        out_w,
        out_h,
        config.fps,
        auto_bitrate,
        config.replay_duration_secs,
        auto_ram
    );

    match create_shared_d3d11_device(Some(0)) {
        Ok(ctx) => {
            if let Some(info) = ctx.adapter_info {
                println!(
                    "  D3D11 adapter : {} (VRAM={} MiB, FL={:?})",
                    info.description,
                    info.dedicated_video_memory_bytes / (1024 * 1024),
                    ctx.feature_level
                );
            } else {
                println!("  D3D11 device  : created (FL={:?})", ctx.feature_level);
            }
        }
        Err(err) => println!("  D3D11 device  : unavailable ({err})"),
    }

    match list_audio_endpoints(AudioSourceKind::SystemLoopback) {
        Ok(devs) => println!("  Render audio  : {} active device(s)", devs.len()),
        Err(err) => println!("  Render audio  : error ({err})"),
    }
    match list_audio_endpoints(AudioSourceKind::Microphone) {
        Ok(devs) => println!("  Capture audio : {} active device(s)", devs.len()),
        Err(err) => println!("  Capture audio : error ({err})"),
    }
    println!("  Monitors      : {} detected", monitors.len());
    for m in &monitors {
        println!("    - {}", m.display_label());
    }
}

fn run_capture_smoke(
    mut config: Config,
    clock: QpcClock,
    codec: VideoCodec,
    out_path: PathBuf,
) -> ExitCode {
    config.codec = codec;
    config.fps = 60;
    config.replay_duration_secs = 15;

    let mut engine = ReplayEngine::new(&config, clock, None);
    engine.start(&config);

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        let h = engine.health();
        if h.state == CaptureState::Armed && h.frames_encoded >= 90 {
            break;
        }
    }

    let health = engine.health();
    println!(
        "Capture smoke ({codec:?}): state={} capture='{}' encoder='{}' {}x{}@{}fps encode_ms={:.2} encoded={} dropped={} buffered={:.2}MiB sys_audio='{}'({}) mic_audio='{}'({})",
        health.state.as_str(),
        health.capture_backend,
        health.encoder_backend,
        health.width,
        health.height,
        health.fps,
        health.encode_frame_ms,
        health.frames_encoded,
        health.frames_dropped,
        health.buffered_bytes as f64 / (1024.0 * 1024.0),
        health.system_audio_status,
        health.system_audio_packets,
        health.mic_audio_status,
        health.mic_audio_packets
    );

    let t_save = Instant::now();
    let save_res = engine.save_replay_blocking(10, out_path.clone());
    let save_ms = t_save.elapsed().as_millis();
    engine.stop();

    match save_res {
        Ok(mux) => {
            let bytes = match std::fs::read(&mux.output_path) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("shadowrs: failed to read saved mp4: {e}");
                    return ExitCode::FAILURE;
                }
            };
            match parse_top_level_boxes(&bytes) {
                Ok(boxes) => {
                    let tags: Vec<String> = boxes
                        .iter()
                        .map(|b| String::from_utf8_lossy(&b.0).into_owned())
                        .collect();
                    println!(
                        "Saved '{}' in {} ms: {} bytes, {} video samples ({} KF), {} audio tracks (sys={}, mic={}), {:.2}s, boxes={:?}",
                        mux.output_path.display(),
                        save_ms,
                        mux.total_bytes,
                        mux.video_sample_count,
                        mux.keyframe_count,
                        mux.audio_track_count,
                        mux.system_audio_samples,
                        mux.mic_audio_samples,
                        mux.duration_ms as f64 / 1000.0,
                        tags
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("shadowrs: MP4 box validation failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Err(err) => {
            eprintln!("shadowrs: capture smoke save failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_player_smoke(input_mp4: PathBuf, out_dir: PathBuf) -> ExitCode {
    if let Err(err) = std::fs::create_dir_all(&out_dir) {
        eprintln!("shadowrs: failed to create player smoke out_dir: {err}");
        return ExitCode::FAILURE;
    }

    // 1. Verify hardware zero-copy player opens PAUSED on frame 0 (no auto-play noise!),
    //    then transitions cleanly to Play + Seek + synchronous file-handle release.
    let d3d = match create_shared_d3d11_device(Some(0)).or_else(|_| create_shared_d3d11_device(None))
    {
        Ok(ctx) => ctx,
        Err(err) => {
            eprintln!("shadowrs: player smoke D3D11 init failed: {err}");
            return ExitCode::FAILURE;
        }
    };

    let session = match PlayerSession::open(
        input_mp4.clone(),
        &d3d.device,
        &d3d.context,
        None,
        false,
    ) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("shadowrs: PlayerSession::open failed: {err}");
            return ExitCode::FAILURE;
        }
    };
    let snap_paused_init = session.snapshot();
    std::thread::sleep(Duration::from_millis(220));
    let snap_still_paused = session.snapshot();
    if snap_paused_init.playing
        || snap_still_paused.playing
        || snap_paused_init.frame_counter == 0
        || snap_still_paused.frame_counter != snap_paused_init.frame_counter
    {
        eprintln!(
            "shadowrs: player did not stay paused on first frame (playing={}, frames={}->{})",
            snap_still_paused.playing, snap_paused_init.frame_counter, snap_still_paused.frame_counter
        );
        session.close();
        return ExitCode::FAILURE;
    }

    session.play();
    std::thread::sleep(Duration::from_millis(450));
    let snap_play = session.snapshot();
    session.seek(snap_play.duration_100ns / 2);
    std::thread::sleep(Duration::from_millis(250));
    let snap_seek = session.snapshot();
    session.close();

    println!(
        "Player smoke: {}x{}@{:.1}fps hw={} paused_init_ok=true audio_tracks={} dur={:.2}s frames_decoded={} pos_after_seek={:.2}s",
        snap_play.width,
        snap_play.height,
        snap_play.fps,
        snap_play.hardware_accel,
        snap_play.audio_track_count,
        snap_play.duration_100ns as f64 / 10_000_000.0,
        snap_seek.frame_counter,
        snap_seek.position_100ns as f64 / 10_000_000.0
    );

    // 2. Verify Lossless Trim (< 1 s, multi-track preserved).
    let dur = snap_play.duration_100ns.max(20_000_000);
    let in_100ns = (dur / 5).max(0);
    let out_100ns = ((dur * 4) / 5).max(in_100ns + 5_000_000).min(dur);
    let trim_out = out_dir.join("smoke_trim.mp4");
    let t_trim = Instant::now();
    match lossless_trim_mp4(&input_mp4, &trim_out, in_100ns, out_100ns) {
        Ok(tr) => {
            println!(
                "Lossless trim: {} ms, {} bytes, {:.2}s, tracks={} -> '{}'",
                t_trim.elapsed().as_millis(),
                tr.total_bytes,
                tr.duration_ms as f64 / 1000.0,
                tr.track_count,
                tr.output_path.display()
            );
        }
        Err(err) => {
            eprintln!("shadowrs: lossless_trim_mp4 failed: {err}");
            return ExitCode::FAILURE;
        }
    }

    // 3. Verify Discord 10 MB export (NVENC H.264 + single mixed stereo AAC-LC, <= 9.8 MB).
    let disc_out = out_dir.join("smoke_discord_10mb.mp4");
    let t_disc = Instant::now();
    match export_for_discord(
        &input_mp4,
        &disc_out,
        in_100ns,
        out_100ns,
        DiscordPreset::Limit10Mb,
        1.0,
        1.0,
    ) {
        Ok(exp) => {
            let mb = exp.total_bytes as f64 / 1_000_000.0;
            println!(
                "Discord 10MB export: {:.2} s, {} bytes ({:.2} MB), {:.2}s, {} kbps H.264 -> '{}'",
                t_disc.elapsed().as_secs_f64(),
                exp.total_bytes,
                mb,
                exp.duration_ms as f64 / 1000.0,
                exp.video_bitrate_kbps,
                exp.output_path.display()
            );
            if exp.total_bytes > 9_800_000 {
                eprintln!("shadowrs: Discord 10MB export exceeded 9.8 MB limit ({} bytes)", exp.total_bytes);
                return ExitCode::FAILURE;
            }
        }
        Err(err) => {
            eprintln!("shadowrs: export_for_discord failed: {err}");
            return ExitCode::FAILURE;
        }
    }

    // 4. Re-open both derived MP4s in PlayerSession to verify NVDEC playback & track counts.
    for (label, path, expected_audio) in [
        ("trim_verify", &trim_out, 2usize),
        ("discord_verify", &disc_out, 1usize),
    ] {
        match PlayerSession::open(path.clone(), &d3d.device, &d3d.context, None, true) {
            Ok(s) => {
                std::thread::sleep(Duration::from_millis(350));
                let sn = s.snapshot();
                s.close();
                println!(
                    "Player {label}: {}x{}@{:.1}fps hw={} audio_tracks={} dur={:.2}s frames={}",
                    sn.width,
                    sn.height,
                    sn.fps,
                    sn.hardware_accel,
                    sn.audio_track_count,
                    sn.duration_100ns as f64 / 10_000_000.0,
                    sn.frame_counter
                );
                if sn.audio_track_count != expected_audio || sn.frame_counter == 0 {
                    eprintln!(
                        "shadowrs: {label} verification failed (audio={} expected {}, frames={})",
                        sn.audio_track_count, expected_audio, sn.frame_counter
                    );
                    return ExitCode::FAILURE;
                }
            }
            Err(err) => {
                eprintln!("shadowrs: {label} PlayerSession::open failed: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    ExitCode::SUCCESS
}

fn run_hdr_smoke(mut config: Config, clock: QpcClock, out_dir: PathBuf) -> ExitCode {
    if let Err(err) = std::fs::create_dir_all(&out_dir) {
        eprintln!("shadowrs: failed to create hdr smoke dir: {err}");
        return ExitCode::FAILURE;
    }

    // 1. Verify DXGI IDXGIOutput6 monitor enumeration & HDR status.
    let monitors = enumerate_monitors();
    println!("Monitors ({}):", monitors.len());
    for m in &monitors {
        println!("  - {}", m.display_label());
    }
    if monitors.is_empty() {
        eprintln!("shadowrs: enumerate_monitors returned 0 monitors");
        return ExitCode::FAILURE;
    }

    // 2. Live HDR10 10-bit P010 + AV1 NVENC capture + Manual Recording (Alt+F9) + Screenshot (Alt+F1).
    config.codec = VideoCodec::Av1;
    config.fps = 60;
    config.replay_duration_secs = 15;

    let mut engine = ReplayEngine::new(&config, clock, None);
    engine.start_with_hdr_override(&config, HdrMode::ForceOn);

    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(80));
        let h = engine.health();
        if h.state == CaptureState::Armed && h.frames_encoded >= 20 {
            break;
        }
    }

    let h0 = engine.health();
    println!(
        "HDR10 engine: state={} capture='{}' encoder='{}' hdr10={} {}x{}@{}fps encoded={}",
        h0.state.as_str(),
        h0.capture_backend,
        h0.encoder_backend,
        h0.is_hdr10,
        h0.width,
        h0.height,
        h0.fps,
        h0.frames_encoded
    );
    if !h0.is_hdr10 || h0.frames_encoded < 10 {
        eprintln!("shadowrs: HDR10 engine did not arm cleanly");
        engine.stop();
        return ExitCode::FAILURE;
    }

    // 3. Screenshot (Alt+F1) directly from HDR10 FP16 GPU surface -> ACES tonemap -> PNG.
    let shot_path = out_dir.join("smoke_hdr_shot.png");
    match engine.trigger_screenshot_blocking(shot_path.clone()) {
        Ok(shot) => {
            let bytes = std::fs::read(&shot.output_path).unwrap_or_default();
            if bytes.len() < 1024 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
                eprintln!("shadowrs: invalid PNG screenshot output");
                engine.stop();
                return ExitCode::FAILURE;
            }
            println!(
                "HDR screenshot: {}x{} {} bytes hdr_tonemapped={} -> '{}'",
                shot.width,
                shot.height,
                shot.total_bytes,
                shot.was_hdr_tonemapped,
                shot.output_path.display()
            );
        }
        Err(err) => {
            eprintln!("shadowrs: screenshot failed: {err}");
            engine.stop();
            return ExitCode::FAILURE;
        }
    }

    // 4. Manual recording (Alt+F9) on the SAME live NVENC + dual AAC stream (zero double encode).
    let manual_path = out_dir.join("smoke_manual_hdr10.mp4");
    if let Err(err) = engine.start_manual_recording(&config, Some(manual_path.clone()), None) {
        eprintln!("shadowrs: start_manual_recording failed: {err}");
        engine.stop();
        return ExitCode::FAILURE;
    }
    std::thread::sleep(Duration::from_millis(1200));
    let manual_res = match engine.stop_manual_recording() {
        Ok(Some(m)) => m,
        Ok(None) => {
            eprintln!("shadowrs: stop_manual_recording returned None");
            engine.stop();
            return ExitCode::FAILURE;
        }
        Err(err) => {
            eprintln!("shadowrs: stop_manual_recording failed: {err}");
            engine.stop();
            return ExitCode::FAILURE;
        }
    };
    println!(
        "Manual rec (Alt+F9): {} bytes, {} frames ({} KF), {} audio tracks, {:.2}s -> '{}'",
        manual_res.total_bytes,
        manual_res.video_sample_count,
        manual_res.keyframe_count,
        manual_res.audio_track_count,
        manual_res.duration_ms as f64 / 1000.0,
        manual_res.output_path.display()
    );

    // 5. Save HDR10 Instant Replay (Alt+F10) and stop engine.
    let replay_path = out_dir.join("smoke_replay_hdr10.mp4");
    let replay_res = match engine.save_replay_blocking(10, replay_path.clone()) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("shadowrs: HDR10 replay save failed: {err}");
            engine.stop();
            return ExitCode::FAILURE;
        }
    };
    engine.stop();

    // Verify HDR10 metadata boxes (`colr`/`mdcv`/`clli`) exist in both manual & replay MP4s,
    // and survive Lossless Trim + open cleanly in PlayerSession with `is_hdr10 == true`.
    let d3d = match create_shared_d3d11_device(Some(0)).or_else(|_| create_shared_d3d11_device(None))
    {
        Ok(ctx) => ctx,
        Err(err) => {
            eprintln!("shadowrs: D3D11 init failed: {err}");
            return ExitCode::FAILURE;
        }
    };

    for (tag, p) in [("manual_hdr10", &manual_res.output_path), ("replay_hdr10", &replay_res.output_path)] {
        let raw = std::fs::read(p).unwrap_or_default();
        let has_colr = raw.windows(4).any(|w| w == b"colr");
        let has_mdcv = raw.windows(4).any(|w| w == b"mdcv");
        let has_clli = raw.windows(4).any(|w| w == b"clli");
        if !(has_colr && has_mdcv && has_clli) {
            eprintln!("shadowrs: {tag} missing HDR10 boxes (colr={has_colr} mdcv={has_mdcv} clli={has_clli})");
            return ExitCode::FAILURE;
        }
        match PlayerSession::open(p.clone(), &d3d.device, &d3d.context, None, true) {
            Ok(sess) => {
                std::thread::sleep(Duration::from_millis(300));
                let sn = sess.snapshot();
                sess.close();
                println!(
                    "HDR player verify ({tag}): {}x{}@{:.1}fps hdr10={} hw={} audio={} frames={}",
                    sn.width, sn.height, sn.fps, sn.is_hdr10, sn.hardware_accel, sn.audio_track_count, sn.frame_counter
                );
                if !sn.is_hdr10 || sn.frame_counter == 0 {
                    eprintln!("shadowrs: {tag} player HDR10 verify failed");
                    return ExitCode::FAILURE;
                }
            }
            Err(err) => {
                eprintln!("shadowrs: {tag} PlayerSession::open failed: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    let hdr_trim_path = out_dir.join("smoke_hdr10_trim.mp4");
    match lossless_trim_mp4(&replay_res.output_path, &hdr_trim_path, 0, 20_000_000) {
        Ok(tr) => {
            let raw = std::fs::read(&tr.output_path).unwrap_or_default();
            let ok = raw.windows(4).any(|w| w == b"colr")
                && raw.windows(4).any(|w| w == b"mdcv")
                && raw.windows(4).any(|w| w == b"clli");
            println!(
                "HDR10 lossless trim: {} bytes, tracks={}, hdr_boxes_preserved={}",
                tr.total_bytes, tr.track_count, ok
            );
            if !ok {
                eprintln!("shadowrs: HDR10 trim dropped colr/mdcv/clli");
                return ExitCode::FAILURE;
            }
        }
        Err(err) => {
            eprintln!("shadowrs: HDR10 lossless trim failed: {err}");
            return ExitCode::FAILURE;
        }
    }

    ExitCode::SUCCESS
}

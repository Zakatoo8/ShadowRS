//! Application configuration with schema versioning, strict validation, automatic bitrate &
//! RAM sizing, corruption backup (`.bak`), and atomic persistence (`.tmp` + `sync_all` + rename).

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::Utc;
use serde::{Deserialize, Serialize};

pub const CURRENT_SCHEMA_VERSION: u32 = 3;

pub const MIN_FPS: u32 = 15;
pub const MAX_FPS: u32 = 360;
pub const DEFAULT_FPS: u32 = 60;

pub const MIN_AUTO_BITRATE_KBPS: u32 = 15_000;
pub const MAX_AUTO_BITRATE_KBPS: u32 = 130_000;

pub const MIN_REPLAY_SECS: u32 = 15;
pub const MAX_REPLAY_SECS: u32 = 1_200; // 20 minutes max
pub const DEFAULT_REPLAY_SECS: u32 = 120;

pub const MIN_REPLAY_MAX_MEMORY_MB: u32 = 64;
pub const MAX_REPLAY_MAX_MEMORY_MB: u32 = 8_192;

// Win32 MOD_* constants kept as plain u32 so config stays pure and serializable.
pub const MOD_ALT_FLAG: u32 = 0x0001;
pub const MOD_CONTROL_FLAG: u32 = 0x0002;
pub const MOD_SHIFT_FLAG: u32 = 0x0004;
pub const MOD_WIN_FLAG: u32 = 0x0008;
pub const MOD_NOREPEAT_FLAG: u32 = 0x4000;
const ALLOWED_MODIFIERS_MASK: u32 =
    MOD_ALT_FLAG | MOD_CONTROL_FLAG | MOD_SHIFT_FLAG | MOD_WIN_FLAG | MOD_NOREPEAT_FLAG;

// Win32 VK_* constants for default ShadowPlay-style bindings.
const VK_M: u32 = 0x4D;
const VK_Z: u32 = 0x5A;
const VK_F1: u32 = 0x70;
const VK_F9: u32 = 0x78;
const VK_F10: u32 = 0x79;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    #[default]
    Av1,
    Hevc,
    H264,
}

impl VideoCodec {
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Av1 => "AV1",
            Self::Hevc => "HEVC",
            Self::H264 => "H.264",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Av1 => {
                "Лучший выбор для RTX 40/50: максимальное качество при самом маленьком размере файла."
            }
            Self::Hevc => "Оптимальный баланс качества и веса для RTX 20/30 и старых карт.",
            Self::H264 => {
                "Максимальная совместимость со всеми плеерами и соцсетями, файлы весят чуть больше."
            }
        }
    }
}

/// Internal HDR10 capture policy (always `Auto` for regular recording; `ForceOn` kept for smoke tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HdrMode {
    #[default]
    Auto,
    Off,
    ForceOn,
}

/// Internal hardware NVENC workload profile.
/// Live recording always runs `MaxFps` (<1% gaming FPS impact); offline Discord export uses `Quality`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NvencProfile {
    /// Preset P2 + LowLatency, AQ disabled — runs strictly on dedicated NVENC ASIC (<1% FPS impact).
    #[default]
    MaxFps,
    /// Preset P4 + Spatial AQ (no Temporal AQ).
    Balanced,
    /// Preset P4 + HighQuality + Spatial & Temporal AQ — used for offline Discord compression.
    Quality,
}

/// Target recording resolution; defaults to `Native` (monitor's own pixel resolution).
/// Never upscales above native source dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordResolution {
    #[default]
    Native,
    P1440,
    P1080,
    P720,
}

impl RecordResolution {
    pub const fn max_height(self) -> Option<u32> {
        match self {
            Self::Native => None,
            Self::P1440 => Some(1440),
            Self::P1080 => Some(1080),
            Self::P720 => Some(720),
        }
    }

    /// Computes even-aligned output `(width, height)` preserving aspect ratio and never upscaling.
    pub fn resolve_dimensions(self, src_w: u32, src_h: u32) -> (u32, u32) {
        let sw = (src_w.max(2)) & !1;
        let sh = (src_h.max(2)) & !1;
        let Some(cap_h) = self.max_height() else {
            return (sw.max(2), sh.max(2));
        };
        if sh <= cap_h {
            return (sw.max(2), sh.max(2));
        }
        let scaled_w = ((sw as f64) * (cap_h as f64) / (sh as f64)).round() as u32;
        let out_w = (scaled_w.max(2)) & !1;
        let out_h = (cap_h.max(2)) & !1;
        (out_w.max(2), out_h.max(2))
    }

    /// Returns deduplicated resolution options for a monitor of size `(src_w, src_h)`,
    /// ordered from lowest to highest so `<` decreases and `>` increases the resolution.
    /// Always reports exact pixel dimensions (never "Родное").
    pub fn options_for_monitor(src_w: u32, src_h: u32) -> Vec<(Self, (u32, u32))> {
        let candidates = [Self::Native, Self::P1440, Self::P1080, Self::P720];
        let mut out: Vec<(Self, (u32, u32))> = Vec::with_capacity(4);
        for res in candidates {
            let dims = res.resolve_dimensions(src_w, src_h);
            if !out.iter().any(|(_, d)| *d == dims) {
                out.push((res, dims));
            }
        }
        out.reverse(); // Ascending order: e.g. 1280x720 -> 1920x1080 -> 2560x1440
        out
    }
}

/// Computes automatic high-quality video bitrate (kbps) for `(out_w, out_h, fps, codec)`
/// matching ShadowPlay High clarity with zero macroblocking even in fast-motion gameplay:
/// - Base at 1080p @ 60 fps: `AV1 = 24 Mbps`, `HEVC = 30 Mbps`, `H.264 = 40 Mbps` (VBR peak 1.5x).
/// - Pixel scaling: `(out_w * out_h / (1920 * 1080))^0.78` (~1.56x at 1440p, ~2.95x at 4K).
/// - FPS scaling: `(fps / 60)^0.62` (~1.54x at 120 fps, ~1.87x at 165 fps, ~2.36x at 240 fps).
/// - Rounded to the nearest `1000 kbps`, clamped to `15_000..=130_000 kbps`.
pub fn compute_auto_bitrate_kbps(out_w: u32, out_h: u32, fps: u32, codec: VideoCodec) -> u32 {
    let base_kbps = match codec {
        VideoCodec::Av1 => 24_000.0_f64,
        VideoCodec::Hevc => 30_000.0_f64,
        VideoCodec::H264 => 40_000.0_f64,
    };
    let pixels = (out_w.max(2) as f64) * (out_h.max(2) as f64);
    let pixel_scale = (pixels / (1920.0 * 1080.0)).powf(0.78);
    let fps_clamped = fps.clamp(MIN_FPS, MAX_FPS) as f64;
    let fps_scale = (fps_clamped / 60.0).powf(0.62);
    let raw_kbps = base_kbps * pixel_scale * fps_scale;
    let rounded = ((raw_kbps / 1000.0).round() as u32).saturating_mul(1000);
    rounded.clamp(MIN_AUTO_BITRATE_KBPS, MAX_AUTO_BITRATE_KBPS)
}

/// Builds the ordered FPS stepper choices tailored to the active monitor's refresh rate.
pub fn build_fps_stepper_options(monitor_hz: Option<u32>) -> Vec<u32> {
    let mut steps = vec![30u32, 60, 120, 144, 165, 240];
    if let Some(hz) = monitor_hz {
        let clamped_hz = hz.clamp(MIN_FPS, MAX_FPS);
        let cap = clamped_hz.max(60);
        steps.retain(|&v| v <= cap);
        if !steps.contains(&clamped_hz) {
            steps.push(clamped_hz);
        }
    }
    steps.sort_unstable();
    steps.dedup();
    steps
}

/// Queries total physical system RAM (in MiB) via Win32 `GlobalMemoryStatusEx`.
pub fn query_system_total_ram_mb() -> Option<u32> {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
    let mb = status.ullTotalPhys / (1024 * 1024);
    u32::try_from(mb).ok().filter(|&v| v >= 512)
}

/// Computes the maximum safe Instant Replay RAM ceiling (in MiB) so the buffer never pushes
/// Windows into pagefile swapping or causes game stutters (at most 25% of physical RAM,
/// floored at 512 MiB and capped at `MAX_REPLAY_MAX_MEMORY_MB`).
pub fn safe_replay_ram_ceiling_mb(total_system_ram_mb: Option<u32>) -> u32 {
    let Some(total_mb) = total_system_ram_mb else {
        return 4_096;
    };
    let quarter = ((total_mb as f64) * 0.25).floor() as u32;
    let aligned = (quarter / 64) * 64;
    aligned.clamp(512, MAX_REPLAY_MAX_MEMORY_MB)
}

/// Estimates the RAM budget (in MiB) required to hold `duration_secs` of Instant Replay
/// at `bitrate_kbps` plus ~512 kbps audio headroom and 20% VBR/GOP burst margin.
pub fn estimate_replay_ram_mb(duration_secs: u32, bitrate_kbps: u32) -> u32 {
    let total_kbps = (bitrate_kbps as f64) + 512.0;
    let bytes = total_kbps * 1000.0 / 8.0 * (duration_secs as f64) * 1.20;
    let mb = (bytes / (1024.0 * 1024.0)).ceil() as u32;
    let rounded = mb.div_ceil(64) * 64;
    rounded.clamp(MIN_REPLAY_MAX_MEMORY_MB, MAX_REPLAY_MAX_MEMORY_MB)
}

/// Computes the automatic, swap-safe Instant Replay RAM cap (MiB) from target resolution, FPS,
/// codec, duration, and actual physical system memory.
pub fn compute_auto_replay_ram_mb(
    out_w: u32,
    out_h: u32,
    fps: u32,
    codec: VideoCodec,
    duration_secs: u32,
) -> u32 {
    let bitrate_kbps = compute_auto_bitrate_kbps(out_w, out_h, fps, codec);
    let ideal_mb = estimate_replay_ram_mb(duration_secs, bitrate_kbps);
    let safe_cap = safe_replay_ram_ceiling_mb(query_system_total_ram_mb());
    ideal_mb.min(safe_cap)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyBinding {
    /// Win32 modifier bitmask (`MOD_ALT`, `MOD_CONTROL`, `MOD_SHIFT`, `MOD_WIN`, `MOD_NOREPEAT`).
    pub modifiers: u32,
    /// Win32 Virtual-Key code (`VK_*`).
    pub vk: u32,
}

impl HotkeyBinding {
    pub const fn new(modifiers: u32, vk: u32) -> Self {
        Self { modifiers, vk }
    }

    pub fn is_valid(self) -> bool {
        self.vk != 0 && self.vk <= 0xFE
    }

    pub fn sanitized(self, fallback: Self) -> Self {
        if !self.is_valid() {
            return fallback;
        }
        Self {
            modifiers: self.modifiers & ALLOWED_MODIFIERS_MASK,
            vk: self.vk,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    pub toggle_overlay: HotkeyBinding,
    pub save_replay: HotkeyBinding,
    pub toggle_record: HotkeyBinding,
    pub screenshot: HotkeyBinding,
    pub toggle_mic_mute: HotkeyBinding,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            toggle_overlay: HotkeyBinding::new(MOD_ALT_FLAG | MOD_NOREPEAT_FLAG, VK_Z),
            save_replay: HotkeyBinding::new(MOD_ALT_FLAG | MOD_NOREPEAT_FLAG, VK_F10),
            toggle_record: HotkeyBinding::new(MOD_ALT_FLAG | MOD_NOREPEAT_FLAG, VK_F9),
            screenshot: HotkeyBinding::new(MOD_ALT_FLAG | MOD_NOREPEAT_FLAG, VK_F1),
            toggle_mic_mute: HotkeyBinding::new(MOD_ALT_FLAG | MOD_NOREPEAT_FLAG, VK_M),
        }
    }
}

impl HotkeyConfig {
    pub fn sanitize(&mut self) {
        let def = Self::default();
        self.toggle_overlay = self.toggle_overlay.sanitized(def.toggle_overlay);
        self.save_replay = self.save_replay.sanitized(def.save_replay);
        self.toggle_record = self.toggle_record.sanitized(def.toggle_record);
        self.screenshot = self.screenshot.sanitized(def.screenshot);
        self.toggle_mic_mute = self.toggle_mic_mute.sanitized(def.toggle_mic_mute);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub schema_version: u32,
    pub codec: VideoCodec,
    pub record_resolution: RecordResolution,
    pub fps: u32,
    pub replay_duration_secs: u32,
    pub cfr_pacing: bool,
    pub monitor_device_name: Option<String>,
    pub system_audio_device_id: Option<String>,
    pub mic_audio_device_id: Option<String>,
    pub mic_muted: bool,
    /// Lowercased `.exe` names explicitly split into their own MP4 audio tracks (e.g. `"discord.exe"`).
    /// All unchecked applications are mixed into the shared `"Основной звук"` track without duplication.
    pub split_audio_apps: Vec<String>,
    pub output_dir: PathBuf,
    pub sort_by_game_folder: bool,
    pub autostart: bool,
    pub hotkeys: HotkeyConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            codec: VideoCodec::default(),
            record_resolution: RecordResolution::default(),
            fps: DEFAULT_FPS,
            replay_duration_secs: DEFAULT_REPLAY_SECS,
            cfr_pacing: true,
            monitor_device_name: None,
            system_audio_device_id: None,
            mic_audio_device_id: None,
            mic_muted: false,
            split_audio_apps: Vec::new(),
            output_dir: default_output_dir(),
            sort_by_game_folder: true,
            autostart: false,
            hotkeys: HotkeyConfig::default(),
        }
    }
}

/// Sanitizes an `f32` before clamping so `NaN`, `+inf`, and `-inf` never survive `.clamp()`.
#[inline]
pub fn sanitize_f32(value: f32, default: f32, min: f32, max: f32) -> f32 {
    if !value.is_finite() {
        default
    } else {
        value.clamp(min, max)
    }
}

fn sanitize_optional_nonempty(opt: &mut Option<String>) {
    if let Some(s) = opt {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            *opt = None;
        } else if trimmed.len() != s.len() {
            *s = trimmed.to_owned();
        }
    }
}

pub fn default_config_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ShadowRS")
        .join("config.json")
}

pub fn default_output_dir() -> PathBuf {
    dirs::video_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn legacy_shadowrs_output_dir() -> PathBuf {
    default_output_dir().join("ShadowRS")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigLoadStatus {
    Loaded,
    CreatedDefault,
    CorruptedBackedUp {
        backup_path: PathBuf,
        parse_error: String,
    },
}

#[derive(Debug, Clone)]
pub struct ConfigLoadOutcome {
    pub config: Config,
    pub status: ConfigLoadStatus,
    pub migrated: bool,
}

#[derive(Debug)]
pub enum ConfigError {
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    Serialize(serde_json::Error),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io {
                action,
                path,
                source,
            } => write!(f, "config {action} failed for '{}': {source}", path.display()),
            Self::Serialize(err) => write!(f, "config serialization failed: {err}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Enforces all numeric bounds, valid paths, deduplicated split audio list, and valid hotkeys.
    pub fn sanitize(&mut self) {
        self.schema_version = CURRENT_SCHEMA_VERSION;
        self.fps = self.fps.clamp(MIN_FPS, MAX_FPS);
        self.replay_duration_secs = self
            .replay_duration_secs
            .clamp(MIN_REPLAY_SECS, MAX_REPLAY_SECS);

        sanitize_optional_nonempty(&mut self.monitor_device_name);
        sanitize_optional_nonempty(&mut self.system_audio_device_id);
        sanitize_optional_nonempty(&mut self.mic_audio_device_id);

        self.split_audio_apps = self
            .split_audio_apps
            .iter()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        self.split_audio_apps.sort();
        self.split_audio_apps.dedup();

        if self.output_dir.as_os_str().is_empty() {
            self.output_dir = default_output_dir();
        }

        self.hotkeys.sanitize();
    }

    /// Loads config from `path`.
    ///
    /// - If the file does not exist, returns defaults (`CreatedDefault`) without writing to disk.
    /// - If the file contains malformed JSON, backs it up to `<path>.bak` and returns defaults.
    pub fn load_from_path(path: &Path) -> Result<ConfigLoadOutcome, ConfigError> {
        let raw = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut config = Self::default();
                config.sanitize();
                return Ok(ConfigLoadOutcome {
                    config,
                    status: ConfigLoadStatus::CreatedDefault,
                    migrated: false,
                });
            }
            Err(source) => {
                return Err(ConfigError::Io {
                    action: "read",
                    path: path.to_path_buf(),
                    source,
                });
            }
        };

        match serde_json::from_str::<Config>(&raw) {
            Ok(mut config) => {
                let migrated = config.schema_version < CURRENT_SCHEMA_VERSION;
                // Migrate legacy v1/v2 default `<Videos>\ShadowRS` cleanly to `<Videos>`.
                if migrated && config.output_dir == legacy_shadowrs_output_dir() {
                    config.output_dir = default_output_dir();
                }
                config.sanitize();
                Ok(ConfigLoadOutcome {
                    config,
                    status: ConfigLoadStatus::Loaded,
                    migrated,
                })
            }
            Err(parse_err) => {
                let backup_path = backup_corrupted_file(path)?;
                let mut config = Self::default();
                config.sanitize();
                Ok(ConfigLoadOutcome {
                    config,
                    status: ConfigLoadStatus::CorruptedBackedUp {
                        backup_path,
                        parse_error: parse_err.to_string(),
                    },
                    migrated: false,
                })
            }
        }
    }

    /// Atomically persists the sanitized config to `path` via a temp file + `sync_all()` + rename.
    pub fn save_to_path(&self, path: &Path) -> Result<(), ConfigError> {
        let mut sanitized = self.clone();
        sanitized.sanitize();

        let json = serde_json::to_string_pretty(&sanitized).map_err(ConfigError::Serialize)?;

        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
                    action: "create_dir_all",
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
        }

        let tmp_path = unique_temp_path(path);
        let write_result = (|| -> Result<(), ConfigError> {
            let mut file = File::create(&tmp_path).map_err(|source| ConfigError::Io {
                action: "create_temp",
                path: tmp_path.clone(),
                source,
            })?;
            file.write_all(json.as_bytes())
                .map_err(|source| ConfigError::Io {
                    action: "write_temp",
                    path: tmp_path.clone(),
                    source,
                })?;
            file.sync_all().map_err(|source| ConfigError::Io {
                action: "sync_temp",
                path: tmp_path.clone(),
                source,
            })?;
            drop(file);

            fs::rename(&tmp_path, path).map_err(|source| ConfigError::Io {
                action: "atomic_rename",
                path: path.to_path_buf(),
                source,
            })?;
            Ok(())
        })();

        if write_result.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }

        write_result
    }
}

fn unique_temp_path(target: &Path) -> PathBuf {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut os = target.as_os_str().to_os_string();
    os.push(format!(".tmp.{}.{seq}", std::process::id()));
    PathBuf::from(os)
}

fn backup_corrupted_file(path: &Path) -> Result<PathBuf, ConfigError> {
    let mut base_bak = path.as_os_str().to_os_string();
    base_bak.push(".bak");
    let base_bak_path = PathBuf::from(base_bak);

    let backup_path = if !base_bak_path.exists() {
        base_bak_path
    } else {
        let stamp = Utc::now().format("%Y%m%d_%H%M%S_%3f");
        let mut stamped = path.as_os_str().to_os_string();
        stamped.push(format!(".{stamp}.bak"));
        PathBuf::from(stamped)
    };

    fs::copy(path, &backup_path).map_err(|source| ConfigError::Io {
        action: "backup_corrupt",
        path: backup_path.clone(),
        source,
    })?;
    Ok(backup_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(name: &str) -> PathBuf {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "shadowrs_cfg_{name}_{}_{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sanitize_clamps_ranges_and_deduplicates_split_apps() {
        let mut cfg = Config {
            schema_version: 0,
            codec: VideoCodec::Hevc,
            fps: 999,
            replay_duration_secs: 99_999,
            monitor_device_name: Some("   ".into()),
            split_audio_apps: vec![
                " Discord.EXE ".into(),
                "spotify.exe".into(),
                "discord.exe".into(),
                "   ".into(),
            ],
            output_dir: PathBuf::new(),
            hotkeys: HotkeyConfig {
                toggle_overlay: HotkeyBinding::new(0xFFFF_FFFF, 0),
                ..HotkeyConfig::default()
            },
            ..Config::default()
        };

        cfg.sanitize();

        assert_eq!(cfg.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(cfg.fps, MAX_FPS);
        assert_eq!(cfg.replay_duration_secs, MAX_REPLAY_SECS);
        assert_eq!(cfg.monitor_device_name, None);
        assert_eq!(
            cfg.split_audio_apps,
            vec!["discord.exe".to_string(), "spotify.exe".to_string()]
        );
        assert!(!cfg.output_dir.as_os_str().is_empty());
        assert_eq!(cfg.hotkeys.toggle_overlay, HotkeyConfig::default().toggle_overlay);

        assert_eq!(sanitize_f32(f32::NAN, 1.0, 0.0, 2.0), 1.0);
        assert_eq!(sanitize_f32(f32::NEG_INFINITY, 1.0, 0.0, 2.0), 1.0);
        assert_eq!(sanitize_f32(-5.0, 1.0, 0.0, 2.0), 0.0);
        assert_eq!(sanitize_f32(5.0, 1.0, 0.0, 2.0), 2.0);
    }

    #[test]
    fn auto_bitrate_scales_cleanly_by_codec_resolution_and_fps() {
        // Exact 1080p @ 60 high-quality base values.
        assert_eq!(compute_auto_bitrate_kbps(1920, 1080, 60, VideoCodec::Av1), 24_000);
        assert_eq!(compute_auto_bitrate_kbps(1920, 1080, 60, VideoCodec::Hevc), 30_000);
        assert_eq!(compute_auto_bitrate_kbps(1920, 1080, 60, VideoCodec::H264), 40_000);

        // 1440p @ 60 AV1 ≈ 24_000 * 1.566 -> 38_000 kbps.
        assert_eq!(compute_auto_bitrate_kbps(2560, 1440, 60, VideoCodec::Av1), 38_000);

        // 1440p @ 165 AV1 ≈ 37_584 * 1.872 -> 70_000 kbps.
        assert_eq!(compute_auto_bitrate_kbps(2560, 1440, 165, VideoCodec::Av1), 70_000);

        // 4K @ 60 AV1 ≈ 24_000 * 2.949 -> 71_000 kbps.
        assert_eq!(compute_auto_bitrate_kbps(3840, 2160, 60, VideoCodec::Av1), 71_000);

        // Bounds enforced.
        assert_eq!(
            compute_auto_bitrate_kbps(1280, 720, 30, VideoCodec::Av1),
            MIN_AUTO_BITRATE_KBPS
        );
        assert_eq!(
            compute_auto_bitrate_kbps(3840, 2160, 240, VideoCodec::H264),
            MAX_AUTO_BITRATE_KBPS
        );

        // Swap-safe RAM ceiling scales cleanly with physical memory.
        assert_eq!(safe_replay_ram_ceiling_mb(Some(16_384)), 4_096);
        assert_eq!(safe_replay_ram_ceiling_mb(Some(32_768)), 8_192);
        assert_eq!(safe_replay_ram_ceiling_mb(Some(65_536)), 8_192);
        assert_eq!(safe_replay_ram_ceiling_mb(Some(8_192)), 2_048);
        assert!(query_system_total_ram_mb().unwrap_or(0) >= 2_048);
    }

    #[test]
    fn monitor_resolution_and_fps_stepper_options_are_exact() {
        let opts_2k = RecordResolution::options_for_monitor(2560, 1440);
        assert_eq!(
            opts_2k,
            vec![
                (RecordResolution::P720, (1280, 720)),
                (RecordResolution::P1080, (1920, 1080)),
                (RecordResolution::Native, (2560, 1440)),
            ]
        );

        let opts_fhd = RecordResolution::options_for_monitor(1920, 1080);
        assert_eq!(
            opts_fhd,
            vec![
                (RecordResolution::P720, (1280, 720)),
                (RecordResolution::Native, (1920, 1080)),
            ]
        );

        let opts_4k = RecordResolution::options_for_monitor(3840, 2160);
        assert_eq!(
            opts_4k,
            vec![
                (RecordResolution::P720, (1280, 720)),
                (RecordResolution::P1080, (1920, 1080)),
                (RecordResolution::P1440, (2560, 1440)),
                (RecordResolution::Native, (3840, 2160)),
            ]
        );

        assert_eq!(build_fps_stepper_options(Some(165)), vec![30, 60, 120, 144, 165]);
        assert_eq!(
            build_fps_stepper_options(Some(170)),
            vec![30, 60, 120, 144, 165, 170]
        );
        assert_eq!(build_fps_stepper_options(Some(60)), vec![30, 60]);
        assert_eq!(
            build_fps_stepper_options(None),
            vec![30, 60, 120, 144, 165, 240]
        );
    }

    #[test]
    fn corrupted_json_is_backed_up_and_not_silently_destroyed() {
        let dir = temp_test_dir("corrupt");
        let path = dir.join("config.json");
        let bad_payload = "{ \"fps\": 60, BROKEN JSON !!!";
        fs::write(&path, bad_payload).unwrap();

        let outcome = Config::load_from_path(&path).expect("corrupt config should recover");
        match outcome.status {
            ConfigLoadStatus::CorruptedBackedUp {
                backup_path,
                parse_error,
            } => {
                assert!(backup_path.exists(), "backup file must exist");
                assert!(!parse_error.is_empty());
                let backed_up = fs::read_to_string(&backup_path).unwrap();
                assert_eq!(backed_up, bad_payload);
            }
            other => panic!("expected CorruptedBackedUp, got {other:?}"),
        }

        // Loading a second time creates a second timestamped backup without failing.
        let outcome2 = Config::load_from_path(&path).expect("second corrupt load should recover");
        match outcome2.status {
            ConfigLoadStatus::CorruptedBackedUp { backup_path, .. } => {
                assert!(backup_path.exists());
            }
            other => panic!("expected CorruptedBackedUp, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_v2_config_loads_cleanly_ignoring_removed_fields() {
        let dir = temp_test_dir("legacy_v2");
        let path = dir.join("config.json");
        let legacy_dir = legacy_shadowrs_output_dir();
        let legacy_json = serde_json::json!({
            "schema_version": 2,
            "codec": "hevc",
            "nvenc_profile": "quality",
            "hdr_mode": "force_on",
            "fps": 144,
            "bitrate_kbps": 35000,
            "replay_duration_secs": 180,
            "replay_max_memory_mb": 1024,
            "capture_cursor": false,
            "telemetry_hud_enabled": true,
            "audio_track_mode": "all_apps",
            "output_dir": legacy_dir
        })
        .to_string();
        fs::write(&path, legacy_json).unwrap();

        let outcome = Config::load_from_path(&path).expect("legacy config must load cleanly");
        assert_eq!(outcome.status, ConfigLoadStatus::Loaded);
        assert!(outcome.migrated);
        assert_eq!(outcome.config.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(outcome.config.codec, VideoCodec::Hevc);
        assert_eq!(outcome.config.fps, 144);
        assert_eq!(outcome.config.replay_duration_secs, 180);
        assert_eq!(outcome.config.output_dir, default_output_dir());
        assert!(outcome.config.split_audio_apps.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_save_and_reload_roundtrip() {
        let dir = temp_test_dir("roundtrip");
        let path = dir.join("config.json");

        let mut cfg = Config {
            codec: VideoCodec::Av1,
            fps: 120,
            replay_duration_secs: 180,
            mic_muted: true,
            monitor_device_name: Some(r"\\.\DISPLAY1".into()),
            split_audio_apps: vec!["discord.exe".into(), "spotify.exe".into()],
            output_dir: dir.join("Clips"),
            ..Config::default()
        };
        cfg.save_to_path(&path).expect("initial save should succeed");

        cfg.codec = VideoCodec::Hevc;
        cfg.fps = 144;
        cfg.save_to_path(&path).expect("overwrite save should succeed");

        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.json".to_string()]);

        let loaded = Config::load_from_path(&path).expect("reload should succeed");
        assert_eq!(loaded.status, ConfigLoadStatus::Loaded);
        assert_eq!(loaded.config, cfg);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_returns_default_status() {
        let dir = temp_test_dir("missing");
        let path = dir.join("nonexistent.json");
        let outcome = Config::load_from_path(&path).expect("missing file returns defaults");
        assert_eq!(outcome.status, ConfigLoadStatus::CreatedDefault);
        assert_eq!(outcome.config.codec, VideoCodec::Av1);
        let _ = fs::remove_dir_all(&dir);
    }
}

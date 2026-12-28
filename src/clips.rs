//! Clip path sanitization, collision-free naming, library scanning, stale `.part` cleanup,
//! and safe deletion to the Windows Recycle Bin via Shell API.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::{DateTime, Local};
use windows::core::PCWSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::{
    SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE,
    SHFILEOPSTRUCTW,
};

use crate::platform::com::ComGuard;

/// Maximum length in Unicode scalar values for a single sanitized filename stem or folder name.
pub const MAX_COMPONENT_CHARS: usize = 100;
/// Upper bound on suffix attempts when resolving same-second filename collisions.
const MAX_COLLISION_SUFFIX: u32 = 9_999;

/// Supported media extensions shown in the clip gallery.
const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "mov", "webm"];

/// Windows DOS reserved device names (case-insensitive, invalid both bare and with any extension).
const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipEntry {
    pub path: PathBuf,
    pub file_name: String,
    pub game_name: String,
    pub size_bytes: u64,
    pub modified_epoch_secs: u64,
    pub duration_secs: Option<u32>,
    pub extension: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipError {
    EmptyPath,
    PathNotFound(PathBuf),
    CollisionLimitExceeded(PathBuf),
    Com(String),
    ShellOperationFailed { code: i32, aborted: bool },
    Io(String),
}

impl std::fmt::Display for ClipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyPath => write!(f, "clip path is empty"),
            Self::PathNotFound(p) => write!(f, "clip file does not exist: '{}'", p.display()),
            Self::CollisionLimitExceeded(p) => {
                write!(f, "could not find a unique clip filename near '{}'", p.display())
            }
            Self::Com(msg) => write!(f, "COM initialization error: {msg}"),
            Self::ShellOperationFailed { code, aborted } => write!(
                f,
                "SHFileOperationW(FO_DELETE) failed (code=0x{code:08X}, aborted={aborted})"
            ),
            Self::Io(msg) => write!(f, "clip I/O error: {msg}"),
        }
    }
}

impl std::error::Error for ClipError {}

/// Returns `true` if the path component stem (before the first `.`) is a Windows reserved device name.
pub fn is_windows_reserved_name(name: &str) -> bool {
    let trimmed = name.trim().trim_end_matches('.');
    let stem = trimmed.split('.').next().unwrap_or("");
    let upper = stem.to_ascii_uppercase();
    WINDOWS_RESERVED_NAMES.contains(&upper.as_str())
}

/// Sanitizes an arbitrary string (e.g., active game title or clip label) into a safe Windows
/// file or directory name component.
///
/// - Replaces Windows forbidden characters (`< > : " / \ | ? *`) and control chars (`<= 0x1F`, `0x7F`).
/// - Trims leading/trailing spaces and dots (Windows forbids trailing dots/spaces).
/// - Collapses repeated whitespace and underscores.
/// - Escapes Windows reserved device names (`CON`, `NUL`, `PRN`, `AUX`, `COM1..9`, `LPT1..9`,
///   including with extensions like `CON.mp4` or `nul.txt`).
/// - Truncates safely at UTF-8 char boundaries to `MAX_COMPONENT_CHARS`.
pub fn sanitize_windows_component(raw: &str, fallback: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_COMPONENT_CHARS));
    let mut prev_space_or_sep = false;

    for ch in raw.chars() {
        let is_forbidden = matches!(
            ch,
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\x00'..='\x1F' | '\x7F'
        );

        if is_forbidden {
            if !prev_space_or_sep && !cleaned.is_empty() {
                cleaned.push('_');
                prev_space_or_sep = true;
            }
        } else if ch.is_whitespace() {
            if !prev_space_or_sep && !cleaned.is_empty() {
                cleaned.push(' ');
                prev_space_or_sep = true;
            }
        } else {
            cleaned.push(ch);
            prev_space_or_sep = ch == '_';
        }
    }

    // Trim leading/trailing spaces, dots, and underscores.
    let trimmed = cleaned
        .trim_matches(|c: char| c.is_whitespace() || c == '.' || c == '_')
        .to_string();

    let mut truncated: String = trimmed.chars().take(MAX_COMPONENT_CHARS).collect();
    truncated = truncated
        .trim_end_matches(|c: char| c.is_whitespace() || c == '.')
        .to_string();

    if truncated.is_empty() {
        let fb = fallback
            .trim_matches(|c: char| c.is_whitespace() || c == '.')
            .to_string();
        return if fb.is_empty() || is_windows_reserved_name(&fb) {
            "Clip".to_string()
        } else {
            fb
        };
    }

    if is_windows_reserved_name(&truncated) {
        let mut safe = format!("_{truncated}");
        safe = safe.chars().take(MAX_COMPONENT_CHARS).collect();
        return safe;
    }

    truncated
}

/// Generates a collision-free clip path inside `base_dir` (optionally nested in a sanitized
/// `game_name` subfolder).
///
/// Checks both the final target `<path>.<ext>` AND its atomic staging file `<path>.<ext>.part`
/// so rapid saves within the same second never overwrite each other.
pub fn generate_unique_clip_path(
    base_dir: &Path,
    game_name: Option<&str>,
    sort_by_game_folder: bool,
    prefix: &str,
    timestamp: DateTime<Local>,
    extension: &str,
) -> Result<PathBuf, ClipError> {
    let target_dir = if sort_by_game_folder {
        let folder = sanitize_windows_component(game_name.unwrap_or("Desktop"), "Desktop");
        base_dir.join(folder)
    } else {
        base_dir.to_path_buf()
    };

    let safe_prefix = sanitize_windows_component(prefix, "Replay");
    let safe_ext = extension
        .trim_start_matches('.')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    let ext = if safe_ext.is_empty() {
        "mp4".to_string()
    } else {
        safe_ext
    };

    let stamp = timestamp.format("%Y-%m-%d_%H-%M-%S");
    let base_stem = sanitize_windows_component(&format!("{safe_prefix}_{stamp}"), "Replay");

    let candidate = target_dir.join(format!("{base_stem}.{ext}"));
    if !path_or_part_exists(&candidate) {
        return Ok(candidate);
    }

    for suffix in 1..=MAX_COLLISION_SUFFIX {
        let next = target_dir.join(format!("{base_stem}_{suffix:03}.{ext}"));
        if !path_or_part_exists(&next) {
            return Ok(next);
        }
    }

    Err(ClipError::CollisionLimitExceeded(candidate))
}

/// Returns the staging `.part` path corresponding to a final output file (e.g. `clip.mp4` -> `clip.mp4.part`).
pub fn part_path_for(final_path: &Path) -> PathBuf {
    let mut os = final_path.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

fn path_or_part_exists(final_path: &Path) -> bool {
    final_path.exists() || part_path_for(final_path).exists()
}

/// Scans `root_dir` (both top-level and immediate game subdirectories) for finished video clips,
/// ignoring temporary `.part` / `.tmp` files, sorted newest-first.
pub fn scan_clips(root_dir: &Path) -> Vec<ClipEntry> {
    let mut results = Vec::new();
    if !root_dir.is_dir() {
        return results;
    }

    collect_clips_in_dir(root_dir, "Desktop", &mut results);

    if let Ok(entries) = fs::read_dir(root_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let game_name = entry.file_name().to_string_lossy().into_owned();
                collect_clips_in_dir(&path, &game_name, &mut results);
            }
        }
    }

    results.sort_by(|a, b| {
        b.modified_epoch_secs
            .cmp(&a.modified_epoch_secs)
            .then_with(|| b.file_name.cmp(&a.file_name))
    });
    results
}

fn collect_clips_in_dir(dir: &Path, game_name: &str, out: &mut Vec<ClipEntry>) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };

    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(ext_raw) = path.extension().and_then(OsStr::to_str) else {
            continue;
        };
        let ext = ext_raw.to_ascii_lowercase();
        if !VIDEO_EXTENSIONS.contains(&ext.as_str()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let modified_epoch_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let duration_secs = if ext == "mp4" || ext == "mov" {
            probe_mp4_duration_secs(&path)
        } else {
            None
        };

        out.push(ClipEntry {
            file_name: entry.file_name().to_string_lossy().into_owned(),
            path,
            game_name: game_name.to_owned(),
            size_bytes: meta.len(),
            modified_epoch_secs,
            duration_secs,
            extension: ext,
        });
    }
}

/// Fast zero-decode ISO-BMFF `mvhd` duration probe (skips `mdat` via seek, <0.1 ms per file).
pub fn probe_mp4_duration_secs(path: &Path) -> Option<u32> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut pos = 0u64;
    let mut hdr = [0u8; 16];

    for _ in 0..32 {
        if pos + 8 > file_len {
            break;
        }
        file.seek(SeekFrom::Start(pos)).ok()?;
        file.read_exact(&mut hdr[..8]).ok()?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let tag = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, header_len) = if size32 == 1 {
            if pos + 16 > file_len {
                break;
            }
            file.read_exact(&mut hdr[8..16]).ok()?;
            let size64 = u64::from_be_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ]);
            (size64, 16u64)
        } else if size32 == 0 {
            (file_len.saturating_sub(pos), 8u64)
        } else {
            (size32, 8u64)
        };

        if box_size < header_len || pos.saturating_add(box_size) > file_len {
            break;
        }

        if &tag == b"moov" {
            let moov_end = pos + box_size;
            let mut inner = pos + header_len;
            for _ in 0..64 {
                if inner + 8 > moov_end {
                    break;
                }
                file.seek(SeekFrom::Start(inner)).ok()?;
                file.read_exact(&mut hdr[..8]).ok()?;
                let s32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
                let itag = [hdr[4], hdr[5], hdr[6], hdr[7]];
                if s32 < 8 || inner.saturating_add(s32) > moov_end {
                    break;
                }
                if &itag == b"mvhd" && s32 >= 28 {
                    let mut mvhd = [0u8; 32];
                    let to_read = (s32 as usize - 8).min(32);
                    file.read_exact(&mut mvhd[..to_read]).ok()?;
                    let version = mvhd[0];
                    if version == 0 && to_read >= 20 {
                        let timescale =
                            u32::from_be_bytes([mvhd[12], mvhd[13], mvhd[14], mvhd[15]]) as u64;
                        let dur =
                            u32::from_be_bytes([mvhd[16], mvhd[17], mvhd[18], mvhd[19]]) as u64;
                        return dur.checked_div(timescale).map(|s| s as u32);
                    } else if version == 1 && to_read >= 32 {
                        let timescale =
                            u32::from_be_bytes([mvhd[20], mvhd[21], mvhd[22], mvhd[23]]) as u64;
                        let dur = u64::from_be_bytes([
                            mvhd[24], mvhd[25], mvhd[26], mvhd[27], mvhd[28], mvhd[29], mvhd[30],
                            mvhd[31],
                        ]);
                        return dur.checked_div(timescale).map(|s| s as u32);
                    }
                    return None;
                }
                inner = inner.saturating_add(s32);
            }
            return None;
        }

        pos = pos.saturating_add(box_size);
    }
    None
}

/// Removes orphaned `*.part` staging files left behind by a crash or sudden power loss.
/// Returns the number of removed `.part` files.
pub fn cleanup_stale_part_files(root_dir: &Path) -> usize {
    let mut removed = 0usize;
    if !root_dir.is_dir() {
        return 0;
    }

    removed += remove_part_files_in_dir(root_dir);
    if let Ok(entries) = fs::read_dir(root_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                removed += remove_part_files_in_dir(&path);
            }
        }
    }
    removed
}

fn remove_part_files_in_dir(dir: &Path) -> usize {
    let mut removed = 0usize;
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|e| e.eq_ignore_ascii_case("part"))
            && fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// Safely moves a clip file to the Windows Recycle Bin using `SHFileOperationW(FO_DELETE)`
/// with `FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT`.
pub fn move_to_recycle_bin(path: &Path) -> Result<(), ClipError> {
    if path.as_os_str().is_empty() {
        return Err(ClipError::EmptyPath);
    }
    if !path.exists() {
        return Err(ClipError::PathNotFound(path.to_path_buf()));
    }

    // SHFileOperationW expects an absolute path (without \\?\ verbatim prefix) that is double-null-terminated.
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let cleaned = strip_verbatim_prefix(&canonical);

    // Ensure COM is initialized on the calling thread without breaking an existing apartment.
    let _com = ComGuard::attach_existing_or_sta().map_err(|e| ClipError::Com(e.to_string()))?;

    let mut wide: Vec<u16> = cleaned.as_os_str().encode_wide().collect();
    wide.push(0);
    wide.push(0); // Required double null terminator for SHFILEOPSTRUCTW::pFrom.

    let mut op = SHFILEOPSTRUCTW {
        hwnd: HWND::default(),
        wFunc: FO_DELETE,
        pFrom: PCWSTR(wide.as_ptr()),
        pTo: PCWSTR::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT).0 as u16,
        fAnyOperationsAborted: false.into(),
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: PCWSTR::null(),
    };

    // SAFETY: `op.pFrom` points to a valid double-null-terminated UTF-16 buffer alive for the call.
    let result = unsafe { SHFileOperationW(&mut op) };
    let aborted = op.fAnyOperationsAborted.as_bool();
    if result != 0 || aborted {
        return Err(ClipError::ShellOperationFailed {
            code: result,
            aborted,
        });
    }
    Ok(())
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::sync::atomic::{AtomicU64, Ordering};

    static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "shadowrs_clips_{label}_{}_{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn filters_all_windows_reserved_device_names() {
        let reserved = [
            "CON", "con", "Con", "PRN", "AUX", "NUL", "COM1", "COM9", "LPT1", "LPT9", "CON.mp4",
            "nul.txt", "prn.tar.gz", "COM3.", "aux   ",
        ];
        for name in reserved {
            assert!(
                is_windows_reserved_name(name),
                "expected '{name}' to be detected as reserved"
            );
            let safe = sanitize_windows_component(name, "Game");
            assert!(
                !is_windows_reserved_name(&safe),
                "sanitized '{name}' -> '{safe}' must not be reserved"
            );
            assert!(safe.starts_with('_'));
        }

        assert!(!is_windows_reserved_name("Counter-Strike 2"));
        assert!(!is_windows_reserved_name("CONSOLE"));
        assert!(!is_windows_reserved_name("COM10"));
    }

    #[test]
    fn sanitizes_special_chars_trailing_dots_and_empty_inputs() {
        let sanitized = sanitize_windows_component("Cyberpunk: 2077 <HDR> / v2.1...", "Desktop");
        assert_eq!(sanitized, "Cyberpunk_2077 HDR_v2.1");
        assert!(!sanitized.chars().any(|c| "<>:\"/\\|?*".contains(c)));
        assert_eq!(
            sanitize_windows_component("   ...***???   ", "Desktop"),
            "Desktop"
        );
        assert_eq!(
            sanitize_windows_component("Игра:\t«Сталкер 2»\r\n", "Desktop"),
            "Игра_«Сталкер 2»"
        );
        // Trailing dots and spaces must never survive.
        let s = sanitize_windows_component("Apex Legends...   ", "Desktop");
        assert!(!s.ends_with('.'));
        assert!(!s.ends_with(' '));
    }

    #[test]
    fn unique_clip_paths_resolve_same_second_and_part_collisions() {
        let dir = temp_dir("unique");
        let ts = Local.with_ymd_and_hms(2026, 12, 27, 18, 30, 0).unwrap();

        let p1 = generate_unique_clip_path(&dir, Some("CS2"), true, "Replay", ts, "mp4").unwrap();
        assert_eq!(p1, dir.join("CS2").join("Replay_2026-12-27_18-30-00.mp4"));

        // Simulate existing finished clip.
        fs::create_dir_all(p1.parent().unwrap()).unwrap();
        fs::write(&p1, b"mp4").unwrap();

        let p2 = generate_unique_clip_path(&dir, Some("CS2"), true, "Replay", ts, "mp4").unwrap();
        assert_eq!(
            p2,
            dir.join("CS2").join("Replay_2026-12-27_18-30-00_001.mp4")
        );

        // Simulate an in-progress `.part` file occupying `_001`.
        fs::write(part_path_for(&p2), b"partial").unwrap();

        let p3 = generate_unique_clip_path(&dir, Some("CS2"), true, "Replay", ts, "mp4").unwrap();
        assert_eq!(
            p3,
            dir.join("CS2").join("Replay_2026-12-27_18-30-00_002.mp4")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scanner_finds_clips_and_ignores_and_cleans_part_files() {
        let dir = temp_dir("scan");
        let game_dir = dir.join("Elden Ring");
        fs::create_dir_all(&game_dir).unwrap();

        fs::write(dir.join("root_clip.mp4"), b"12345").unwrap();
        fs::write(game_dir.join("boss_kill.mp4"), b"123456789").unwrap();
        fs::write(game_dir.join("crashed.mp4.part"), b"partial").unwrap();
        fs::write(game_dir.join("notes.txt"), b"ignore").unwrap();

        let clips = scan_clips(&dir);
        assert_eq!(clips.len(), 2);
        assert!(clips.iter().any(|c| c.game_name == "Elden Ring" && c.file_name == "boss_kill.mp4"));
        assert!(clips.iter().any(|c| c.game_name == "Desktop" && c.file_name == "root_clip.mp4"));

        let removed = cleanup_stale_part_files(&dir);
        assert_eq!(removed, 1);
        assert!(!game_dir.join("crashed.mp4.part").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_mp4_duration_reads_mvhd_duration_accurately() {
        let dir = temp_dir("mvhd_dur");
        let path = dir.join("clip.mp4");
        // Build minimal ftyp + moov(mvhd v0: timescale=1000, duration=75000 => 75s) + mdat.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&16u32.to_be_bytes());
        bytes.extend_from_slice(b"ftypisom\x00\x00\x02\x00");

        let mut mvhd = Vec::new();
        mvhd.extend_from_slice(&36u32.to_be_bytes());
        mvhd.extend_from_slice(b"mvhd");
        mvhd.extend_from_slice(&[0u8; 4]); // version 0 + flags
        mvhd.extend_from_slice(&[0u8; 8]); // creation + modification
        mvhd.extend_from_slice(&1_000u32.to_be_bytes()); // timescale = 1000
        mvhd.extend_from_slice(&75_000u32.to_be_bytes()); // duration = 75s
        mvhd.extend_from_slice(&[0u8; 8]); // padding

        let moov_size = (8 + mvhd.len()) as u32;
        bytes.extend_from_slice(&moov_size.to_be_bytes());
        bytes.extend_from_slice(b"moov");
        bytes.extend_from_slice(&mvhd);
        bytes.extend_from_slice(&16u32.to_be_bytes());
        bytes.extend_from_slice(b"mdat\x00\x00\x00\x00\x00\x00\x00\x00");

        fs::write(&path, &bytes).unwrap();
        assert_eq!(probe_mp4_duration_secs(&path), Some(75));
        let _ = fs::remove_dir_all(&dir);
    }
}

//! Rotating file logger (`%APPDATA%\ShadowRS\shadowrs.log`) paired with an
//! in-memory ring buffer of recent events and per-subsystem errors for UI diagnostics.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;

/// Maximum log file size before rotating `shadowrs.log` -> `shadowrs.log.1`.
pub const DEFAULT_MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
/// Maximum number of structured entries kept in RAM for live UI inspection.
pub const DEFAULT_MEMORY_RING_CAPACITY: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Subsystem {
    App,
    Config,
    Platform,
    Hotkeys,
    Capture,
    Encoder,
    AudioSys,
    AudioMic,
    Muxer,
    Clips,
    Ui,
}

impl Subsystem {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App => "App",
            Self::Config => "Config",
            Self::Platform => "Platform",
            Self::Hotkeys => "Hotkeys",
            Self::Capture => "Capture",
            Self::Encoder => "Encoder",
            Self::AudioSys => "AudioSys",
            Self::AudioMic => "AudioMic",
            Self::Muxer => "Muxer",
            Self::Clips => "Clips",
            Self::Ui => "Ui",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub timestamp_utc: DateTime<Utc>,
    pub level: LogLevel,
    pub subsystem: Subsystem,
    pub message: String,
}

impl LogEntry {
    pub fn format_line(&self) -> String {
        format!(
            "[{}] [{}] [{}] {}",
            self.timestamp_utc.format("%Y-%m-%d %H:%M:%S%.3fZ"),
            self.level.as_str(),
            self.subsystem.as_str(),
            self.message
        )
    }
}

/// Core logger state usable both globally and in isolated unit tests.
pub struct RingLogger {
    entries: VecDeque<LogEntry>,
    max_entries: usize,
    last_errors: HashMap<Subsystem, LogEntry>,
    log_path: Option<PathBuf>,
    max_file_bytes: u64,
    echo_stderr: bool,
}

impl RingLogger {
    pub fn new(
        log_path: Option<PathBuf>,
        max_entries: usize,
        max_file_bytes: u64,
        echo_stderr: bool,
    ) -> Self {
        Self {
            entries: VecDeque::with_capacity(max_entries.min(1024)),
            max_entries: max_entries.max(1),
            last_errors: HashMap::new(),
            log_path,
            max_file_bytes: max_file_bytes.max(1024),
            echo_stderr,
        }
    }

    pub fn log_path(&self) -> Option<&Path> {
        self.log_path.as_deref()
    }

    pub fn set_log_path(&mut self, path: Option<PathBuf>) {
        self.log_path = path;
    }

    pub fn set_echo_stderr(&mut self, enabled: bool) {
        self.echo_stderr = enabled;
    }

    pub fn record(&mut self, level: LogLevel, subsystem: Subsystem, message: impl Into<String>) {
        let entry = LogEntry {
            timestamp_utc: Utc::now(),
            level,
            subsystem,
            message: message.into(),
        };
        let line = entry.format_line();

        if self.echo_stderr && level >= LogLevel::Warn {
            eprintln!("{line}");
        }

        if let Some(ref path) = self.log_path {
            self.append_to_file(path, &line);
        }

        if level == LogLevel::Error {
            self.last_errors.insert(subsystem, entry.clone());
        }

        if self.entries.len() >= self.max_entries {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    fn append_to_file(&self, path: &Path, line: &str) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }

        if let Ok(meta) = fs::metadata(path) {
            if meta.len() >= self.max_file_bytes {
                let rotated = rotated_log_path(path);
                let _ = fs::remove_file(&rotated);
                let _ = fs::rename(path, &rotated);
            }
        }

        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{line}");
        }
    }

    pub fn recent_entries(&self, limit: usize) -> Vec<LogEntry> {
        let skip = self.entries.len().saturating_sub(limit);
        self.entries.iter().skip(skip).cloned().collect()
    }

    pub fn recent_errors(&self, limit: usize) -> Vec<LogEntry> {
        let mut errs: Vec<LogEntry> = self
            .entries
            .iter()
            .filter(|e| e.level == LogLevel::Error)
            .cloned()
            .collect();
        if errs.len() > limit {
            let drain_count = errs.len() - limit;
            errs.drain(0..drain_count);
        }
        errs
    }

    pub fn last_error_for(&self, subsystem: Subsystem) -> Option<LogEntry> {
        self.last_errors.get(&subsystem).cloned()
    }

    pub fn clear_error_for(&mut self, subsystem: Subsystem) {
        self.last_errors.remove(&subsystem);
    }
}

fn rotated_log_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".1");
    PathBuf::from(os)
}

static GLOBAL_LOGGER: OnceLock<Mutex<RingLogger>> = OnceLock::new();

fn global_logger() -> &'static Mutex<RingLogger> {
    GLOBAL_LOGGER.get_or_init(|| {
        Mutex::new(RingLogger::new(
            None,
            DEFAULT_MEMORY_RING_CAPACITY,
            DEFAULT_MAX_LOG_BYTES,
            true,
        ))
    })
}

/// Returns the default log file path: `%APPDATA%\ShadowRS\shadowrs.log`.
pub fn default_log_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ShadowRS")
        .join("shadowrs.log")
}

/// Configures the global ring logger to write to `log_path` (or `%APPDATA%\ShadowRS\shadowrs.log` if `None`).
pub fn init(log_path: Option<PathBuf>) -> PathBuf {
    let resolved = log_path.unwrap_or_else(default_log_path);
    if let Some(parent) = resolved.parent() {
        let _ = fs::create_dir_all(parent);
    }
    // Ensure the file is touchable right away; failure does not crash the app.
    let _ = File::options().create(true).append(true).open(&resolved);

    let mut guard = global_logger().lock();
    guard.set_log_path(Some(resolved.clone()));
    resolved
}

pub fn log(level: LogLevel, subsystem: Subsystem, message: impl Into<String>) {
    global_logger().lock().record(level, subsystem, message);
}

pub fn recent_entries(limit: usize) -> Vec<LogEntry> {
    global_logger().lock().recent_entries(limit)
}

pub fn recent_errors(limit: usize) -> Vec<LogEntry> {
    global_logger().lock().recent_errors(limit)
}

pub fn last_error_for(subsystem: Subsystem) -> Option<LogEntry> {
    global_logger().lock().last_error_for(subsystem)
}

pub fn clear_error_for(subsystem: Subsystem) {
    global_logger().lock().clear_error_for(subsystem);
}

#[macro_export]
macro_rules! log_debug {
    ($sub:expr, $($arg:tt)*) => {
        $crate::logging::log($crate::logging::LogLevel::Debug, $sub, format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_info {
    ($sub:expr, $($arg:tt)*) => {
        $crate::logging::log($crate::logging::LogLevel::Info, $sub, format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_warn {
    ($sub:expr, $($arg:tt)*) => {
        $crate::logging::log($crate::logging::LogLevel::Warn, $sub, format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_error {
    ($sub:expr, $($arg:tt)*) => {
        $crate::logging::log($crate::logging::LogLevel::Error, $sub, format!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_ring_evicts_oldest_and_tracks_last_error_per_subsystem() {
        let mut logger = RingLogger::new(None, 3, DEFAULT_MAX_LOG_BYTES, false);
        logger.record(LogLevel::Info, Subsystem::App, "first");
        logger.record(LogLevel::Error, Subsystem::Capture, "dxgi lost");
        logger.record(LogLevel::Warn, Subsystem::AudioSys, "glitch");
        logger.record(LogLevel::Info, Subsystem::App, "fourth");

        let recent = logger.recent_entries(10);
        assert_eq!(recent.len(), 3);
        assert_eq!(recent[0].message, "dxgi lost");
        assert_eq!(recent[2].message, "fourth");

        let cap_err = logger
            .last_error_for(Subsystem::Capture)
            .expect("capture error should be tracked");
        assert_eq!(cap_err.message, "dxgi lost");
        assert!(logger.last_error_for(Subsystem::Encoder).is_none());

        logger.clear_error_for(Subsystem::Capture);
        assert!(logger.last_error_for(Subsystem::Capture).is_none());
    }

    #[test]
    fn file_logger_rotates_when_threshold_exceeded() {
        let dir = std::env::temp_dir().join(format!(
            "shadowrs_log_test_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("shadowrs.log");
        let rotated = dir.join("shadowrs.log.1");

        let mut logger = RingLogger::new(Some(log_path.clone()), 16, 1024, false);
        for i in 0..40 {
            logger.record(
                LogLevel::Info,
                Subsystem::App,
                format!("entry #{i:03} padding padding padding padding padding"),
            );
        }

        assert!(log_path.exists(), "active log file should exist");
        assert!(rotated.exists(), "rotated .1 log file should exist after threshold");

        let _ = fs::remove_dir_all(&dir);
    }
}

//! Lightweight rotating file logger (~60 lines of core logic, docs/architecture.md §7).
//!
//! Writes to `%LOCALAPPDATA%\quad-explorer\logs\quad-explorer.log`, rotating at 1 MiB while
//! keeping 2 files (`.log` and `.log.1`). Default level is `warn`; `QX_LOG` overrides it.
//! Performs zero I/O while idle.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use log::{LevelFilter, Log, Metadata, Record};

/// Default rotation threshold: 1 MiB (docs/architecture.md §7).
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// Returns `%LOCALAPPDATA%\quad-explorer\logs` (falling back to temp dir if unset).
pub fn default_log_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("quad-explorer").join("logs")
}

/// Parses `QX_LOG` (or a settings value) into a `LevelFilter`, defaulting to `Warn`.
pub fn parse_level(s: Option<&str>) -> LevelFilter {
    match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("off") => LevelFilter::Off,
        Some("error") => LevelFilter::Error,
        Some("warn") => LevelFilter::Warn,
        Some("info") => LevelFilter::Info,
        Some("debug") => LevelFilter::Debug,
        Some("trace") => LevelFilter::Trace,
        _ => LevelFilter::Warn,
    }
}

/// File-backed `log::Log` implementation with single-backup size rotation.
pub struct FileLogger {
    path: PathBuf,
    backup: PathBuf,
    max_bytes: u64,
    level: LevelFilter,
    lock: Mutex<()>,
}

impl FileLogger {
    pub fn new(path: PathBuf, level: LevelFilter, max_bytes: u64) -> Self {
        let mut backup_os = path.as_os_str().to_os_string();
        backup_os.push(".1");
        Self {
            path,
            backup: PathBuf::from(backup_os),
            max_bytes,
            level,
            lock: Mutex::new(()),
        }
    }

    pub fn write_line(&self, line: &str) {
        let Ok(_guard) = self.lock.lock() else {
            return;
        };
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::metadata(&self.path).is_ok_and(|m| m.len() >= self.max_bytes) {
            let _ = fs::remove_file(&self.backup);
            let _ = fs::rename(&self.path, &self.backup);
        }
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = file.write_all(line.as_bytes());
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Log for FileLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= self.level
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let line = format!(
            "{secs} [{}] {}: {}\n",
            record.level(),
            record.target(),
            record.args()
        );
        self.write_line(&line);
    }

    fn flush(&self) {}
}

/// Installs the global file logger using `QX_LOG` (default `warn`).
pub fn init_default() -> PathBuf {
    init_with_dir(&default_log_dir(), LevelFilter::Warn)
}

/// Installs the global file logger in `log_dir`, using `QX_LOG` if set or `settings_level`
/// otherwise (docs/architecture.md §7).
pub fn init_with_dir(log_dir: &Path, settings_level: LevelFilter) -> PathBuf {
    let level = match std::env::var("QX_LOG").ok() {
        Some(v) => parse_level(Some(&v)),
        None => settings_level,
    };
    let log_path = log_dir.join("quad-explorer.log");
    let logger = Box::new(FileLogger::new(log_path.clone(), level, MAX_LOG_BYTES));
    if log::set_boxed_logger(logger).is_ok() {
        log::set_max_level(level);
    }
    log_path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_log_levels_with_warn_default() {
        assert_eq!(parse_level(None), LevelFilter::Warn);
        assert_eq!(parse_level(Some("bogus")), LevelFilter::Warn);
        assert_eq!(parse_level(Some("DEBUG")), LevelFilter::Debug);
        assert_eq!(parse_level(Some("off")), LevelFilter::Off);
        assert_eq!(parse_level(Some("info")), LevelFilter::Info);
    }

    #[test]
    fn rotates_at_limit_and_keeps_two_files() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("qx-log-test-{}-{nanos}", std::process::id()));
        let log_file = dir.join("quad-explorer.log");
        let backup_file = dir.join("quad-explorer.log.1");

        let logger = FileLogger::new(log_file.clone(), LevelFilter::Info, 64);
        logger.write_line(&"a".repeat(70));
        assert!(log_file.exists());
        assert!(!backup_file.exists());

        logger.write_line("second\n");
        assert!(log_file.exists());
        assert!(backup_file.exists());
        assert_eq!(fs::read_to_string(&log_file).unwrap(), "second\n");

        // Writing past limit again overwrites `.1`, keeping only 2 files total.
        logger.write_line(&"b".repeat(70));
        logger.write_line("third\n");
        let entries: Vec<_> = fs::read_dir(&dir).unwrap().collect();
        assert_eq!(entries.len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }
}

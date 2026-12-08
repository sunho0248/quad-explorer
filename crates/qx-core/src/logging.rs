//! Lightweight rotating file logger (~60 lines of core logic, docs/architecture.md §7).
//!
//! Writes to `%LOCALAPPDATA%\quad-explorer\logs\quad-explorer.log`, rotating at 1 MiB while
//! keeping 2 files (`.log` and `.log.1`). Default level is `warn`; `QX_LOG` overrides it.
//! Performs zero I/O while idle.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use log::{LevelFilter, Log, Metadata, Record};

/// Default rotation threshold: 1 MiB (docs/architecture.md §7).
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

static GLOBAL_LOGGER: OnceLock<Arc<FileLogger>> = OnceLock::new();

fn level_to_u8(level: LevelFilter) -> u8 {
    match level {
        LevelFilter::Off => 0,
        LevelFilter::Error => 1,
        LevelFilter::Warn => 2,
        LevelFilter::Info => 3,
        LevelFilter::Debug => 4,
        LevelFilter::Trace => 5,
    }
}

fn u8_to_level(v: u8) -> LevelFilter {
    match v {
        0 => LevelFilter::Off,
        1 => LevelFilter::Error,
        2 => LevelFilter::Warn,
        3 => LevelFilter::Info,
        4 => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    }
}

fn backup_path_for(path: &Path) -> PathBuf {
    let mut backup_os = path.as_os_str().to_os_string();
    backup_os.push(".1");
    PathBuf::from(backup_os)
}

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

struct LoggerPaths {
    dir: PathBuf,
    path: PathBuf,
    backup: PathBuf,
}

/// File-backed `log::Log` implementation with single-backup size rotation.
pub struct FileLogger {
    paths: Mutex<LoggerPaths>,
    max_bytes: u64,
    level: AtomicU8,
    env_override: bool,
    write_lock: Mutex<()>,
}

impl FileLogger {
    pub fn new(path: PathBuf, level: LevelFilter, max_bytes: u64) -> Self {
        Self::new_with_override(path, level, max_bytes, false)
    }

    fn new_with_override(
        path: PathBuf,
        level: LevelFilter,
        max_bytes: u64,
        env_override: bool,
    ) -> Self {
        let dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(default_log_dir);
        let backup = backup_path_for(&path);
        Self {
            paths: Mutex::new(LoggerPaths { dir, path, backup }),
            max_bytes,
            level: AtomicU8::new(level_to_u8(level)),
            env_override,
            write_lock: Mutex::new(()),
        }
    }

    pub fn set_dir_and_level(&self, log_dir: &Path, settings_level: LevelFilter) {
        let log_path = log_dir.join("quad-explorer.log");
        let backup = backup_path_for(&log_path);
        if let Ok(mut guard) = self.paths.lock() {
            guard.dir = log_dir.to_path_buf();
            guard.path = log_path;
            guard.backup = backup;
        }
        if !self.env_override {
            self.level
                .store(level_to_u8(settings_level), Ordering::Release);
            log::set_max_level(settings_level);
        }
    }

    pub fn dir(&self) -> PathBuf {
        self.paths
            .lock()
            .map(|g| g.dir.clone())
            .unwrap_or_else(|_| default_log_dir())
    }

    pub fn write_line(&self, line: &str) {
        let Ok(_guard) = self.write_lock.lock() else {
            return;
        };
        let (path, backup) = match self.paths.lock() {
            Ok(p) => (p.path.clone(), p.backup.clone()),
            Err(_) => return,
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::metadata(&path).is_ok_and(|m| m.len() >= self.max_bytes) {
            let _ = fs::remove_file(&backup);
            let _ = fs::rename(&path, &backup);
        }
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = file.write_all(line.as_bytes());
        }
    }

    pub fn path(&self) -> PathBuf {
        self.paths
            .lock()
            .map(|g| g.path.clone())
            .unwrap_or_else(|_| default_log_dir().join("quad-explorer.log"))
    }
}

impl Log for FileLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= u8_to_level(self.level.load(Ordering::Acquire))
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

struct SharedLogHandle(Arc<FileLogger>);

impl Log for SharedLogHandle {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.0.enabled(metadata)
    }

    fn log(&self, record: &Record<'_>) {
        self.0.log(record);
    }

    fn flush(&self) {
        self.0.flush();
    }
}

/// Installs the global file logger using `QX_LOG` (default `warn`). Performs zero filesystem I/O.
pub fn init_default() -> PathBuf {
    init_with_dir(&default_log_dir(), LevelFilter::Warn)
}

/// Installs the global file logger in `log_dir`, using `QX_LOG` if set or `settings_level`
/// otherwise (docs/architecture.md §7). Performs zero filesystem I/O until a record is logged.
pub fn init_with_dir(log_dir: &Path, settings_level: LevelFilter) -> PathBuf {
    let (level, env_override) = match std::env::var("QX_LOG").ok() {
        Some(v) => (parse_level(Some(&v)), true),
        None => (settings_level, false),
    };
    let log_path = log_dir.join("quad-explorer.log");
    let logger = Arc::new(FileLogger::new_with_override(
        log_path.clone(),
        level,
        MAX_LOG_BYTES,
        env_override,
    ));
    if GLOBAL_LOGGER.set(Arc::clone(&logger)).is_ok() {
        if log::set_boxed_logger(Box::new(SharedLogHandle(logger))).is_ok() {
            log::set_max_level(level);
        }
    } else if let Some(existing) = GLOBAL_LOGGER.get() {
        existing.set_dir_and_level(log_dir, settings_level);
    }
    log_path
}

/// Updates the active logger's output directory and settings level (still honoring `QX_LOG`).
/// Performs zero filesystem I/O.
pub fn reconfigure(log_dir: &Path, settings_level: LevelFilter) {
    if let Some(logger) = GLOBAL_LOGGER.get() {
        logger.set_dir_and_level(log_dir, settings_level);
    }
}

/// Returns the currently configured log directory without touching the filesystem.
pub fn current_log_dir() -> PathBuf {
    GLOBAL_LOGGER
        .get()
        .map_or_else(default_log_dir, |l| l.dir())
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

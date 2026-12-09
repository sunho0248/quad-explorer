//! Lightweight rotating file logger (~60 lines of core logic, docs/architecture.md §7).
//!
//! Writes to `%LOCALAPPDATA%\quad-explorer\logs\quad-explorer.log`, rotating at 1 MiB while
//! keeping 2 files (`.log` and `.log.1`). Default level is `warn`; `QX_LOG` overrides it.
//! Performs zero I/O while idle.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use log::{LevelFilter, Log, Metadata, Record};

/// Default rotation threshold: 1 MiB (docs/architecture.md §7).
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// Maximum buffered messages in the non-blocking shutdown diagnostic queue before dropping.
const MAX_NONBLOCKING_LOG_QUEUE: usize = 16;

static GLOBAL_LOGGER: OnceLock<Arc<FileLogger>> = OnceLock::new();

#[cfg(any(test, feature = "test-hooks"))]
pub type LogWriteHook = Arc<dyn Fn() + Send + Sync>;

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

fn format_record_line(level: log::Level, target: &str, msg: &str) -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{secs} [{level}] {target}: {msg}\n")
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

/// File-backed `log::Log` implementation with single-backup size rotation and a non-blocking
/// diagnostic hand-off for shutdown paths.
pub struct FileLogger {
    paths: Mutex<LoggerPaths>,
    max_bytes: u64,
    level: AtomicU8,
    env_override: bool,
    write_lock: Mutex<()>,
    nb_queue: Mutex<VecDeque<String>>,
    nb_worker_active: AtomicBool,
    #[cfg(any(test, feature = "test-hooks"))]
    write_hook: Mutex<Option<LogWriteHook>>,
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
            nb_queue: Mutex::new(VecDeque::new()),
            nb_worker_active: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-hooks"))]
            write_hook: Mutex::new(None),
        }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn set_write_hook(&self, hook: Option<LogWriteHook>) {
        if let Ok(mut g) = self.write_hook.lock() {
            *g = hook;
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
        #[cfg(any(test, feature = "test-hooks"))]
        {
            let hook = self.write_hook.lock().ok().and_then(|g| g.clone());
            if let Some(h) = hook {
                h();
            }
        }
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

    /// Hands off a warning line to a background one-shot flush thread without ever performing
    /// synchronous file I/O or blocking on `write_lock`. Drops the message immediately if the
    /// queue mutex is contended, the bounded queue is full, or spawning fails.
    pub fn try_log_nonblocking(
        self: &Arc<Self>,
        level: log::Level,
        target: &str,
        msg: &str,
    ) -> bool {
        if level > u8_to_level(self.level.load(Ordering::Acquire)) {
            return false;
        }
        let line = format_record_line(level, target, msg);
        let Ok(mut q) = self.nb_queue.try_lock() else {
            return false;
        };
        if q.len() >= MAX_NONBLOCKING_LOG_QUEUE {
            return false;
        }
        q.push_back(line);
        drop(q);

        if !self.nb_worker_active.swap(true, Ordering::AcqRel) {
            let logger = Arc::clone(self);
            if std::thread::Builder::new()
                .name("qx-log-nb".into())
                .spawn(move || logger.drain_nonblocking_queue())
                .is_err()
            {
                self.nb_worker_active.store(false, Ordering::Release);
                if let Ok(mut q) = self.nb_queue.try_lock() {
                    q.clear();
                }
                return false;
            }
        }
        true
    }

    fn drain_nonblocking_queue(&self) {
        loop {
            let next = match self.nb_queue.lock() {
                Ok(mut q) => {
                    if let Some(line) = q.pop_front() {
                        Some(line)
                    } else {
                        self.nb_worker_active.store(false, Ordering::Release);
                        None
                    }
                }
                Err(_) => {
                    self.nb_worker_active.store(false, Ordering::Release);
                    return;
                }
            };
            match next {
                Some(line) => self.write_line(&line),
                None => {
                    // Double-check against a producer that pushed right before we cleared active.
                    let has_more = self.nb_queue.lock().is_ok_and(|q| !q.is_empty());
                    if has_more && !self.nb_worker_active.swap(true, Ordering::AcqRel) {
                        continue;
                    }
                    return;
                }
            }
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
        let line = format_record_line(record.level(), record.target(), &record.args().to_string());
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

/// Non-blocking debug-level hand-off for UI paths (see `warn_nonblocking`).
pub fn debug_nonblocking(target: &str, msg: &str) -> bool {
    if let Some(logger) = GLOBAL_LOGGER.get() {
        logger.try_log_nonblocking(log::Level::Debug, target, msg)
    } else {
        false
    }
}

/// Non-blocking warning hand-off for shutdown/UI paths: never performs synchronous file I/O or
/// takes the logger's file-write mutex on the calling thread, dropping the message if busy/full.
pub fn warn_nonblocking(target: &str, msg: &str) -> bool {
    if let Some(logger) = GLOBAL_LOGGER.get() {
        logger.try_log_nonblocking(log::Level::Warn, target, msg)
    } else {
        false
    }
}

/// Installs or clears a test write hook on the global logger (forbidden in release builds).
#[cfg(any(test, feature = "test-hooks"))]
pub fn set_global_write_hook(hook: Option<LogWriteHook>) {
    if let Some(logger) = GLOBAL_LOGGER.get() {
        logger.set_write_hook(hook);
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

    #[test]
    fn nonblocking_log_never_blocks_on_stalled_sink_and_drops_when_full() {
        use std::sync::Condvar;
        use std::time::{Duration, Instant};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("qx-log-nb-{}-{nanos}", std::process::id()));
        let log_file = dir.join("quad-explorer.log");
        let logger = Arc::new(FileLogger::new(log_file.clone(), LevelFilter::Warn, 1024));

        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);
        logger.set_write_hook(Some(Arc::new(move || {
            {
                let (lock, cvar) = &*entered_c;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
            let (lock, cvar) = &*release_c;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cvar.wait(open).unwrap();
            }
        })));

        // Occupy `write_lock` with a stalled synchronous write on a helper thread.
        let stall_logger = Arc::clone(&logger);
        let stall_thread = std::thread::spawn(move || {
            stall_logger.write_line("stalled-first\n");
        });
        {
            let (lock, cvar) = &*entered;
            let mut started = lock.lock().unwrap();
            while !*started {
                started = cvar.wait(started).unwrap();
            }
        }

        // Calling `try_log_nonblocking` repeatedly while `write_lock` is held must never block,
        // and once the bounded queue fills, excess messages must be dropped immediately.
        let t0 = Instant::now();
        let mut accepted = 0usize;
        let mut dropped = 0usize;
        for i in 0..(MAX_NONBLOCKING_LOG_QUEUE + 10) {
            if logger.try_log_nonblocking(log::Level::Warn, "test", &format!("msg-{i}")) {
                accepted += 1;
            } else {
                dropped += 1;
            }
        }
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "non-blocking log hand-off blocked on stalled sink: {:?}",
            t0.elapsed()
        );
        assert!((1..=MAX_NONBLOCKING_LOG_QUEUE + 1).contains(&accepted));
        assert!(
            dropped > 0,
            "expected excess messages to drop when queue filled"
        );

        // Release the stalled sink so the background threads finish cleanly.
        {
            let (lock, cvar) = &*release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        stall_thread.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && logger.nb_worker_active.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

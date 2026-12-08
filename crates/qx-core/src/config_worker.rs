//! Dedicated on-demand configuration worker (docs/architecture.md §6, §7).
//!
//! Keeps ALL persistence I/O off the startup and UI thread (roaming `%APPDATA%` may be on UNC):
//! - portable-mode detection (`ConfigPaths::resolve`)
//! - `settings.toml` and `session.toml` reads, move-aside backups, and atomic writes
//! - transactional folder-set saves
//! - validated shutdown session saves (`SessionState::save_checked`) with bounded timeout
//!
//! Spawns a single `"qx-config"` thread only while work is queued and exits immediately once the
//! queue drains, preserving the B6 thread budget (`<= 6`) and B7 idle budget (`0` cycles).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use qx_win::{OwnedThread, WinHandle};

use crate::config::{LoadOutcome, SessionSaveOutcome};
use crate::{ConfigPaths, Error, SessionState, Settings};

/// Default bounded wait for pending config/session I/O during shutdown.
pub const DEFAULT_CONFIG_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

/// Wake callback invoked from `"qx-config"` whenever a `ConfigEvent` is ready for the UI thread.
pub type ConfigWakeFn = Arc<dyn Fn() + Send + Sync>;

#[cfg(any(test, feature = "test-hooks"))]
pub type ConfigIoHook = Arc<dyn Fn(&std::path::Path) -> Result<(), Error> + Send + Sync>;

/// Test-only hooks for simulating slow, stalled, or failing config I/O (forbidden in release).
#[cfg(any(test, feature = "test-hooks"))]
#[derive(Clone, Default)]
pub struct ConfigTestHooks {
    pub read_hook: Option<ConfigIoHook>,
    pub write_hook: Option<ConfigIoHook>,
}

/// Request describing what startup persistence data should be loaded off-thread.
#[derive(Debug, Clone)]
pub struct ConfigStartupRequest {
    /// Explicit paths (tests) or `None` to call `ConfigPaths::resolve()` off the startup thread.
    pub override_paths: Option<ConfigPaths>,
    /// Whether the UI intends to restore session state (when `settings.restore_session` is true).
    pub load_session: bool,
}

/// Result of off-thread startup config loading.
#[derive(Debug, Clone)]
pub struct ConfigStartupResult {
    pub paths: ConfigPaths,
    pub settings: LoadOutcome<Settings>,
    pub session: Option<LoadOutcome<SessionState>>,
}

/// Events delivered from `"qx-config"` back to the UI thread.
#[derive(Debug)]
pub enum ConfigEvent {
    StartupLoaded(Box<ConfigStartupResult>),
    SettingsSaved(Result<Settings, Error>),
}

/// Result of `ConfigWorker::shutdown_and_save`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownSaveStatus {
    /// No work was pending or all pending work completed cleanly within the timeout.
    Completed,
    /// Config I/O remained stalled past the bounded timeout; worker was cancelled/detached and
    /// any pending session write was skipped.
    TimedOut,
}

enum ConfigJob {
    StartupLoad(ConfigStartupRequest),
    SaveSettings {
        path: PathBuf,
        settings: Settings,
    },
    SaveSession {
        path: PathBuf,
        session: SessionState,
    },
}

#[derive(Default)]
struct SharedState {
    jobs: VecDeque<ConfigJob>,
    active_thread: Option<Arc<WinHandle>>,
    worker_alive: bool,
    worker_finished: bool,
    shutting_down: bool,
}

struct Shared {
    state: Mutex<SharedState>,
    cvar: Condvar,
}

struct ActiveThreadGuard {
    shared: Arc<Shared>,
}

impl ActiveThreadGuard {
    fn register(shared: Arc<Shared>) -> Self {
        if let Ok(h) = WinHandle::open_current_thread() {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active_thread = Some(Arc::new(h));
        }
        Self { shared }
    }
}

impl Drop for ActiveThreadGuard {
    fn drop(&mut self) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_thread = None;
    }
}

/// On-demand single-worker queue for all config and session filesystem I/O.
pub struct ConfigWorker {
    shared: Arc<Shared>,
    tx: mpsc::Sender<ConfigEvent>,
    rx: mpsc::Receiver<ConfigEvent>,
    wake: ConfigWakeFn,
    shutdown_timeout: Duration,
    worker: Option<OwnedThread>,
    #[cfg(any(test, feature = "test-hooks"))]
    hooks: ConfigTestHooks,
}

impl ConfigWorker {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self::with_shutdown_timeout(wake, DEFAULT_CONFIG_SHUTDOWN_TIMEOUT)
    }

    pub fn with_shutdown_timeout(
        wake: impl Fn() + Send + Sync + 'static,
        shutdown_timeout: Duration,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(SharedState::default()),
                cvar: Condvar::new(),
            }),
            tx,
            rx,
            wake: Arc::new(wake),
            shutdown_timeout,
            worker: None,
            #[cfg(any(test, feature = "test-hooks"))]
            hooks: ConfigTestHooks::default(),
        }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn with_hooks(
        wake: impl Fn() + Send + Sync + 'static,
        shutdown_timeout: Duration,
        hooks: ConfigTestHooks,
    ) -> Self {
        let mut w = Self::with_shutdown_timeout(wake, shutdown_timeout);
        w.hooks = hooks;
        w
    }

    /// Starts resolving `ConfigPaths` and loading `settings.toml` (and optionally `session.toml`)
    /// on the background `"qx-config"` thread. Returns immediately without blocking.
    pub fn submit_startup_load(&mut self, request: ConfigStartupRequest) {
        self.enqueue(ConfigJob::StartupLoad(request));
    }

    /// Submits a candidate `Settings` snapshot to be saved atomically off the UI thread.
    pub fn submit_save_settings(&mut self, path: PathBuf, settings: Settings) {
        self.enqueue(ConfigJob::SaveSettings { path, settings });
    }

    /// Non-blocking poll for completed config events. Also reaps the exited worker handle once
    /// `"qx-config"` has finished draining its queue so zero OS thread handles remain open at idle.
    pub fn try_recv(&mut self) -> Option<ConfigEvent> {
        let ev = self.rx.try_recv().ok();
        self.reap_if_finished();
        ev
    }

    /// Joins and closes the `"qx-config"` OS thread handle if the worker has already exited.
    pub fn reap_if_finished(&mut self) {
        let finished = {
            let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.worker_finished && !st.worker_alive
        };
        if finished && let Some(handle) = self.worker.take() {
            let _ = handle.join();
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.worker_finished = false;
        }
    }

    /// Runs an optional validated session save (`SessionState::save_checked`) on `"qx-config"`
    /// and waits up to `self.shutdown_timeout`. If config I/O is stalled (e.g. unreachable UNC
    /// profile), attempts `CancelSynchronousIo`, detaches the stuck worker, logs a warning, and
    /// returns without hanging shutdown.
    pub fn shutdown_and_save(
        &mut self,
        session_save: Option<(PathBuf, SessionState)>,
    ) -> ShutdownSaveStatus {
        self.shutdown_and_save_with_timeout(session_save, self.shutdown_timeout)
    }

    pub fn shutdown_and_save_with_timeout(
        &mut self,
        session_save: Option<(PathBuf, SessionState)>,
        timeout: Duration,
    ) -> ShutdownSaveStatus {
        let had_session_save = session_save.is_some();
        if let Some((path, session)) = session_save {
            self.enqueue(ConfigJob::SaveSession { path, session });
        }

        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.shutting_down = true;
        if !st.worker_alive {
            drop(st);
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
            return ShutdownSaveStatus::Completed;
        }

        // If no session write is queued (e.g. startup read is still stalled), nudge cancellation
        // right away and bound the wait tightly so shutdown never hangs on a dead UNC profile.
        if !had_session_save && let Some(thread_handle) = st.active_thread.clone() {
            drop(st);
            let _ = thread_handle.cancel_synchronous_io();
            st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        }

        let deadline = Instant::now() + timeout;
        while st.worker_alive {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if rem.is_zero() {
                break;
            }
            let (guard, wait_res) = self
                .shared
                .cvar
                .wait_timeout(st, rem)
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
            if wait_res.timed_out() {
                break;
            }
        }

        if st.worker_alive {
            // Still blocked past the bounded timeout: attempt CancelSynchronousIo and give it a
            // brief window to unwind before detaching.
            let cancel_handle = st.active_thread.clone();
            drop(st);
            if let Some(h) = cancel_handle {
                let _ = h.cancel_synchronous_io();
            }
            let grace = Instant::now() + Duration::from_millis(50);
            let mut st2 = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            while st2.worker_alive {
                let Some(rem) = grace.checked_duration_since(Instant::now()) else {
                    break;
                };
                if rem.is_zero() {
                    break;
                }
                let (guard, wait_res) = self
                    .shared
                    .cvar
                    .wait_timeout(st2, rem)
                    .unwrap_or_else(|e| e.into_inner());
                st2 = guard;
                if wait_res.timed_out() {
                    break;
                }
            }
            if st2.worker_alive {
                // Drop any queued jobs that have not started so the detached thread exits as soon
                // as the stalled I/O unblocks.
                st2.jobs.clear();
                drop(st2);
                if let Some(handle) = self.worker.take() {
                    handle.detach_stuck();
                }
                log::warn!(
                    "config I/O timed out after {timeout:?} during shutdown; skipping session save"
                );
                return ShutdownSaveStatus::TimedOut;
            }
            drop(st2);
        } else {
            drop(st);
        }

        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        ShutdownSaveStatus::Completed
    }

    fn enqueue(&mut self, job: ConfigJob) {
        self.reap_if_finished();
        let need_spawn = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.jobs.push_back(job);
            if st.worker_alive {
                self.shared.cvar.notify_one();
                false
            } else {
                st.worker_alive = true;
                st.worker_finished = false;
                true
            }
        };
        if need_spawn {
            let shared = Arc::clone(&self.shared);
            let tx = self.tx.clone();
            let wake = Arc::clone(&self.wake);
            #[cfg(any(test, feature = "test-hooks"))]
            let hooks = self.hooks.clone();

            match OwnedThread::spawn("qx-config", move || {
                worker_loop(
                    shared,
                    tx,
                    wake,
                    #[cfg(any(test, feature = "test-hooks"))]
                    hooks,
                );
            }) {
                Ok(handle) => {
                    self.worker = Some(handle);
                }
                Err(e) => {
                    let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.worker_alive = false;
                    st.worker_finished = true;
                    st.jobs.clear();
                    self.shared.cvar.notify_all();
                    log::error!("failed to spawn qx-config worker thread: {e}");
                }
            }
        }
    }
}

impl Drop for ConfigWorker {
    fn drop(&mut self) {
        let _ = self.shutdown_and_save(None);
    }
}

fn worker_loop(
    shared: Arc<Shared>,
    tx: mpsc::Sender<ConfigEvent>,
    wake: ConfigWakeFn,
    #[cfg(any(test, feature = "test-hooks"))] hooks: ConfigTestHooks,
) {
    loop {
        let next_job = {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = st.jobs.pop_front() {
                Some(job)
            } else {
                st.worker_alive = false;
                st.worker_finished = true;
                shared.cvar.notify_all();
                None
            }
        };

        let Some(job) = next_job else {
            return;
        };

        let _active = ActiveThreadGuard::register(Arc::clone(&shared));
        match job {
            ConfigJob::StartupLoad(req) => {
                let result = run_startup_load(
                    req,
                    #[cfg(any(test, feature = "test-hooks"))]
                    &hooks,
                );
                let _ = tx.send(ConfigEvent::StartupLoaded(Box::new(result)));
                wake();
            }
            ConfigJob::SaveSettings { path, settings } => {
                let res = run_save_settings(
                    &path,
                    settings,
                    #[cfg(any(test, feature = "test-hooks"))]
                    &hooks,
                );
                let _ = tx.send(ConfigEvent::SettingsSaved(res));
                wake();
            }
            ConfigJob::SaveSession { path, session } => {
                run_save_session(
                    &path,
                    &session,
                    #[cfg(any(test, feature = "test-hooks"))]
                    &hooks,
                );
            }
        }
    }
}

fn run_startup_load(
    req: ConfigStartupRequest,
    #[cfg(any(test, feature = "test-hooks"))] hooks: &ConfigTestHooks,
) -> ConfigStartupResult {
    let paths = req.override_paths.unwrap_or_else(ConfigPaths::resolve);

    #[cfg(any(test, feature = "test-hooks"))]
    let settings_hook_err = hooks
        .read_hook
        .as_ref()
        .and_then(|h| h(&paths.settings_path).err());
    #[cfg(not(any(test, feature = "test-hooks")))]
    let settings_hook_err: Option<Error> = None;

    let settings = if let Some(err) = settings_hook_err {
        LoadOutcome {
            value: Settings::default(),
            existed: false,
            write_protected: true,
            moved_aside: None,
            warnings: vec![format!(
                "could not read settings file '{}': {err}; using defaults",
                paths.settings_path.display()
            )],
        }
    } else {
        Settings::load(&paths.settings_path)
    };

    crate::logging::reconfigure(&paths.log_dir, settings.value.log_level);
    for w in &settings.warnings {
        log::warn!("{w}");
    }

    let session = if req.load_session && settings.value.restore_session {
        #[cfg(any(test, feature = "test-hooks"))]
        let session_hook_err = hooks
            .read_hook
            .as_ref()
            .and_then(|h| h(&paths.session_path).err());
        #[cfg(not(any(test, feature = "test-hooks")))]
        let session_hook_err: Option<Error> = None;

        let out = if let Some(err) = session_hook_err {
            LoadOutcome {
                value: SessionState::default(),
                existed: false,
                write_protected: true,
                moved_aside: None,
                warnings: vec![format!(
                    "could not read session file '{}': {err}; using defaults",
                    paths.session_path.display()
                )],
            }
        } else {
            SessionState::load(&paths.session_path)
        };
        for w in &out.warnings {
            log::warn!("{w}");
        }
        Some(out)
    } else {
        None
    };

    ConfigStartupResult {
        paths,
        settings,
        session,
    }
}

fn run_save_settings(
    path: &std::path::Path,
    settings: Settings,
    #[cfg(any(test, feature = "test-hooks"))] hooks: &ConfigTestHooks,
) -> Result<Settings, Error> {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = hooks.write_hook {
        hook(path)?;
    }
    if let Err(e) = settings.save(path) {
        log::warn!("failed to save settings.toml: {e}");
        return Err(e);
    }
    Ok(settings)
}

fn run_save_session(
    path: &std::path::Path,
    session: &SessionState,
    #[cfg(any(test, feature = "test-hooks"))] hooks: &ConfigTestHooks,
) {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = hooks.write_hook
        && let Err(e) = hook(path)
    {
        log::warn!("failed to save session.toml: {e}");
        return;
    }
    match session.save_checked(path) {
        Ok(SessionSaveOutcome::Saved { warnings, .. }) => {
            for w in warnings {
                log::warn!("{w}");
            }
        }
        Ok(SessionSaveOutcome::SkippedWriteProtected { warnings }) => {
            for w in warnings {
                log::warn!("{w}");
            }
            log::warn!(
                "skipping session.toml save because '{}' is write-protected",
                path.display()
            );
        }
        Err(e) => {
            log::warn!("failed to save session.toml: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir =
                std::env::temp_dir().join(format!("qx-cfgw-{tag}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn worker_loads_and_saves_off_calling_thread_and_exits_when_idle() {
        let _lock = crate::TEST_COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let dir = TempDir::new("idle");
        let paths = ConfigPaths::in_dir(&dir.0);
        let settings = Settings {
            lang: crate::Lang::Ko,
            ..Settings::default()
        };
        settings.save(&paths.settings_path).unwrap();

        let woke = Arc::new(AtomicBool::new(false));
        let woke_c = Arc::clone(&woke);
        let mut worker = ConfigWorker::new(move || {
            woke_c.store(true, Ordering::Release);
        });
        worker.submit_startup_load(ConfigStartupRequest {
            override_paths: Some(paths.clone()),
            load_session: true,
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut loaded = None;
        while Instant::now() < deadline {
            if let Some(ev) = worker.try_recv() {
                loaded = Some(ev);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(woke.load(Ordering::Acquire));
        match loaded.expect("expected StartupLoaded event") {
            ConfigEvent::StartupLoaded(res) => {
                assert_eq!(res.settings.value.lang, crate::Lang::Ko);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Wait briefly for the worker to exit on empty queue and reap its handle.
        let reap_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < reap_deadline {
            worker.reap_if_finished();
            if qx_win::LiveCounters::snapshot().threads == before.threads {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            qx_win::LiveCounters::snapshot().threads,
            before.threads,
            "qx-config worker must exit when idle so B6 thread count returns to baseline"
        );

        let status = worker.shutdown_and_save(Some((
            paths.session_path.clone(),
            SessionState {
                layout: crate::LayoutMode::Single,
                ..SessionState::default()
            },
        )));
        assert_eq!(status, ShutdownSaveStatus::Completed);
        assert!(paths.session_path.is_file());
        drop(worker);
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn stalled_config_io_returns_bounded_on_shutdown() {
        let _lock = crate::TEST_COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let dir = TempDir::new("stalled");
        let paths = ConfigPaths::in_dir(&dir.0);

        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_hook = Arc::clone(&gate);
        let hooks = ConfigTestHooks {
            read_hook: Some(Arc::new(move |_| {
                let (lock, cvar) = &*gate_hook;
                let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*open {
                    open = cvar.wait(open).unwrap_or_else(|e| e.into_inner());
                }
                Ok(())
            })),
            write_hook: None,
        };

        let mut worker = ConfigWorker::with_hooks(|| {}, Duration::from_millis(120), hooks);
        worker.submit_startup_load(ConfigStartupRequest {
            override_paths: Some(paths.clone()),
            load_session: true,
        });

        // Give worker a moment to enter the stalled hook.
        std::thread::sleep(Duration::from_millis(30));

        let t0 = Instant::now();
        let status =
            worker.shutdown_and_save(Some((paths.session_path.clone(), SessionState::default())));
        let elapsed = t0.elapsed();
        assert_eq!(status, ShutdownSaveStatus::TimedOut);
        assert!(
            elapsed < Duration::from_secs(1),
            "shutdown must stay bounded when config I/O stalls (took {elapsed:?})"
        );
        assert!(
            !paths.session_path.exists(),
            "session save must be skipped when shutdown times out on stalled config I/O"
        );

        // Release the stalled hook so the detached worker exits cleanly and live counters recover.
        {
            let (lock, cvar) = &*gate;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cvar.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && qx_win::LiveCounters::snapshot() != before {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }
}

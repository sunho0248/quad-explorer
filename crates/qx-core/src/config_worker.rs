//! Dedicated on-demand configuration worker (docs/architecture.md §6, §7).
//!
//! Keeps ALL persistence I/O off the startup and UI thread (roaming `%APPDATA%` may be on UNC):
//! - portable-mode detection (`ConfigPaths::resolve`)
//! - `settings.toml` and `session.toml` reads, move-aside backups, and atomic writes
//! - transactional folder-set saves
//! - validated shutdown session saves (`SessionState::save_checked_cancellable`) with bounded timeout
//!
//! Spawns a single `"qx-config"` thread only while work is queued and exits immediately once the
//! queue drains, preserving the B6 thread budget (`<= 6`) and B7 idle budget (`0` cycles).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use qx_win::{OwnedThread, WinHandle};

use crate::config::{LoadOutcome, SaveCancelResult, SavePublishGate, SessionSaveOutcome};
use crate::{ConfigPaths, Error, SessionState, Settings};

/// Default bounded wait for pending config/session I/O during shutdown.
pub const DEFAULT_CONFIG_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

/// Wake callback invoked from `"qx-config"` whenever a `ConfigEvent` is ready for the UI thread.
pub type ConfigWakeFn = Arc<dyn Fn() + Send + Sync>;

#[cfg(any(test, feature = "test-hooks"))]
pub type ConfigIoHook = Arc<dyn Fn(&Path) -> Result<(), Error> + Send + Sync>;

#[cfg(any(test, feature = "test-hooks"))]
pub type ConfigPhaseHook = Arc<dyn Fn(&Path) + Send + Sync>;

#[cfg(any(test, feature = "test-hooks"))]
pub type SpawnFailHook = Arc<dyn Fn() -> bool + Send + Sync>;

/// Test-only hooks for simulating slow, stalled, failing, or spawn-failing config I/O
/// (strictly excluded from shipped release builds).
#[cfg(any(test, feature = "test-hooks"))]
#[derive(Clone, Default)]
pub struct ConfigTestHooks {
    pub read_hook: Option<ConfigIoHook>,
    pub write_hook: Option<ConfigIoHook>,
    /// Invoked after writing & flushing `.tmp`, immediately BEFORE `begin_publish()` + rename.
    pub before_publish_hook: Option<ConfigPhaseHook>,
    /// Invoked immediately AFTER `begin_publish()` transitions to `Publishing` (point of no return).
    pub during_publish_hook: Option<ConfigPhaseHook>,
    /// When returning `true`, simulates `OwnedThread::spawn` failure.
    pub fail_spawn: Option<SpawnFailHook>,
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
    SettingsSaved {
        paths: Option<ConfigPaths>,
        result: Result<Settings, Error>,
    },
}

/// Result of `ConfigWorker::shutdown_and_save`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownSaveStatus {
    /// No work was pending or all pending work completed cleanly within the timeout.
    Completed,
    /// Config I/O timed out before atomic publication; pending save was cancelled/skipped and
    /// will not commit.
    TimedOutSkipped,
    /// Config I/O timed out while the atomic replace was already underway (past the point of no
    /// return); on-disk outcome is unknown.
    TimedOutOutcomeUnknown,
    /// Could not spawn `"qx-config"` to run the shutdown save.
    SpawnFailed,
}

enum ConfigJob {
    StartupLoad(ConfigStartupRequest),
    SaveSettings {
        path: Option<PathBuf>,
        settings: Settings,
        gate: Arc<SavePublishGate>,
    },
    SaveSession {
        path: Option<PathBuf>,
        session: SessionState,
        gate: Arc<SavePublishGate>,
    },
}

#[derive(Default)]
struct SharedState {
    jobs: VecDeque<ConfigJob>,
    active_thread: Option<Arc<WinHandle>>,
    active_save_gate: Option<Arc<SavePublishGate>>,
    worker_alive: bool,
    worker_finished: bool,
    shutting_down: bool,
}

struct Shared {
    state: Mutex<SharedState>,
    cvar: Condvar,
}

struct ActiveJobGuard {
    shared: Arc<Shared>,
}

impl ActiveJobGuard {
    fn register(shared: Arc<Shared>, save_gate: Option<Arc<SavePublishGate>>) -> Self {
        let thread_h = WinHandle::open_current_thread().ok().map(Arc::new);
        let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_thread = thread_h;
        st.active_save_gate = save_gate;
        drop(st);
        Self { shared }
    }
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_thread = None;
        st.active_save_gate = None;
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
    /// on the background `"qx-config"` thread. Returns `Err` immediately if the worker thread
    /// cannot be spawned so the UI can clear `config_pending` and continue on defaults.
    pub fn submit_startup_load(&mut self, request: ConfigStartupRequest) -> Result<(), Error> {
        self.enqueue(ConfigJob::StartupLoad(request))
    }

    /// Submits a candidate `Settings` snapshot to be saved atomically off the UI thread.
    /// If `path` is `None`, the worker resolves `ConfigPaths::resolve()` off-thread first.
    /// Returns `Err` immediately if the worker thread cannot be spawned so the UI can clear
    /// `settings_save_in_flight` and allow retry.
    pub fn submit_save_settings(
        &mut self,
        path: Option<PathBuf>,
        settings: Settings,
    ) -> Result<(), Error> {
        let gate = Arc::new(SavePublishGate::new());
        self.enqueue(ConfigJob::SaveSettings {
            path,
            settings,
            gate,
        })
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

    /// Runs an optional validated session save (`SessionState::save_checked_cancellable`) on
    /// `"qx-config"` and waits up to `self.shutdown_timeout`.
    ///
    /// Never performs synchronous file I/O or takes the file logger's blocking mutex on the
    /// calling thread. If a save is still stalled when the timeout expires:
    /// - Before atomic replace (`Preparing -> Cancelled`): cancels the save so it cannot commit
    ///   later, calls `CancelSynchronousIo`, detaches if stuck, and returns `TimedOutSkipped`.
    /// - After atomic replace started (`Publishing`): calls `CancelSynchronousIo`, detaches if
    ///   stuck, logs non-blockingly that the outcome is unknown, and returns
    ///   `TimedOutOutcomeUnknown`.
    pub fn shutdown_and_save(
        &mut self,
        session_save: Option<(Option<PathBuf>, SessionState)>,
    ) -> ShutdownSaveStatus {
        self.shutdown_and_save_with_timeout(session_save, self.shutdown_timeout)
    }

    pub fn shutdown_and_save_with_timeout(
        &mut self,
        session_save: Option<(Option<PathBuf>, SessionState)>,
        timeout: Duration,
    ) -> ShutdownSaveStatus {
        let had_session_save = session_save.is_some();
        let queued_gate = if let Some((path, session)) = session_save {
            let gate = Arc::new(SavePublishGate::new());
            if let Err(e) = self.enqueue(ConfigJob::SaveSession {
                path,
                session,
                gate: Arc::clone(&gate),
            }) {
                crate::logging::warn_nonblocking(
                    module_path!(),
                    &format!("skipping session save on shutdown: {e}"),
                );
                return ShutdownSaveStatus::SpawnFailed;
            }
            Some(gate)
        } else {
            None
        };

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
            // Cancel any queued (unstarted) saves immediately so they can never run later, and
            // atomically inspect/cancel the active save gate BEFORE checking/detaching the thread.
            let mut outcome_unknown = false;
            for job in st.jobs.drain(..) {
                match job {
                    ConfigJob::SaveSettings { gate, .. } | ConfigJob::SaveSession { gate, .. } => {
                        let _ = gate.cancel_on_timeout();
                    }
                    ConfigJob::StartupLoad(_) => {}
                }
            }
            if let Some(ref active_gate) = st.active_save_gate
                && active_gate.cancel_on_timeout() == SaveCancelResult::PublishInFlightUnknown
            {
                outcome_unknown = true;
            }
            if let Some(ref q_gate) = queued_gate
                && q_gate.cancel_on_timeout() == SaveCancelResult::PublishInFlightUnknown
            {
                outcome_unknown = true;
            }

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
                st2.jobs.clear();
                drop(st2);
                if let Some(handle) = self.worker.take() {
                    handle.detach_stuck();
                }
                if outcome_unknown {
                    crate::logging::warn_nonblocking(
                        module_path!(),
                        &format!(
                            "config I/O timed out after {timeout:?} during shutdown while atomic replace was already underway; save outcome is unknown"
                        ),
                    );
                    return ShutdownSaveStatus::TimedOutOutcomeUnknown;
                }
                crate::logging::warn_nonblocking(
                    module_path!(),
                    &format!(
                        "config I/O timed out after {timeout:?} during shutdown; pending save cancelled before publication"
                    ),
                );
                return ShutdownSaveStatus::TimedOutSkipped;
            }
            drop(st2);
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
            return if outcome_unknown {
                ShutdownSaveStatus::TimedOutOutcomeUnknown
            } else {
                ShutdownSaveStatus::TimedOutSkipped
            };
        }
        drop(st);

        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        ShutdownSaveStatus::Completed
    }

    fn enqueue(&mut self, job: ConfigJob) -> Result<(), Error> {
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
            #[cfg(any(test, feature = "test-hooks"))]
            let forced_fail = self.hooks.fail_spawn.as_ref().is_some_and(|f| f());
            #[cfg(not(any(test, feature = "test-hooks")))]
            let forced_fail = false;

            let spawn_res = if forced_fail {
                Err(std::io::Error::other("simulated qx-config spawn failure"))
            } else {
                let shared = Arc::clone(&self.shared);
                let tx = self.tx.clone();
                let wake = Arc::clone(&self.wake);
                #[cfg(any(test, feature = "test-hooks"))]
                let hooks = self.hooks.clone();
                OwnedThread::spawn("qx-config", move || {
                    worker_loop(
                        shared,
                        tx,
                        wake,
                        #[cfg(any(test, feature = "test-hooks"))]
                        hooks,
                    );
                })
            };

            match spawn_res {
                Ok(handle) => {
                    self.worker = Some(handle);
                }
                Err(e) => {
                    let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.worker_alive = false;
                    st.worker_finished = false;
                    st.jobs.clear();
                    self.shared.cvar.notify_all();
                    drop(st);
                    let msg = format!("failed to spawn qx-config worker thread: {e}");
                    crate::logging::warn_nonblocking(module_path!(), &msg);
                    return Err(Error::Config(msg));
                }
            }
        }
        Ok(())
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

        match job {
            ConfigJob::StartupLoad(req) => {
                let _active = ActiveJobGuard::register(Arc::clone(&shared), None);
                let result = run_startup_load(
                    req,
                    #[cfg(any(test, feature = "test-hooks"))]
                    &hooks,
                );
                let _ = tx.send(ConfigEvent::StartupLoaded(Box::new(result)));
                wake();
            }
            ConfigJob::SaveSettings {
                path,
                settings,
                gate,
            } => {
                let _active =
                    ActiveJobGuard::register(Arc::clone(&shared), Some(Arc::clone(&gate)));
                let (resolved_paths, target_path) = match path {
                    Some(p) => (None, p),
                    None => {
                        let resolved = ConfigPaths::resolve();
                        let p = resolved.settings_path.clone();
                        (Some(resolved), p)
                    }
                };
                let res = run_save_settings(
                    &target_path,
                    settings,
                    &gate,
                    #[cfg(any(test, feature = "test-hooks"))]
                    &hooks,
                );
                let _ = tx.send(ConfigEvent::SettingsSaved {
                    paths: resolved_paths,
                    result: res,
                });
                wake();
            }
            ConfigJob::SaveSession {
                path,
                session,
                gate,
            } => {
                let _active =
                    ActiveJobGuard::register(Arc::clone(&shared), Some(Arc::clone(&gate)));
                if gate.is_cancelled() {
                    continue;
                }
                let target_path = path.unwrap_or_else(|| ConfigPaths::resolve().session_path);
                run_save_session(
                    &target_path,
                    &session,
                    &gate,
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
                "could not read settings file '{}': {err}; leaving file untouched and using defaults",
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
                    "could not read session file '{}': {err}; leaving file untouched and using defaults",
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
    path: &Path,
    settings: Settings,
    gate: &SavePublishGate,
    #[cfg(any(test, feature = "test-hooks"))] hooks: &ConfigTestHooks,
) -> Result<Settings, Error> {
    if gate.is_cancelled() {
        return Err(Error::Cancelled);
    }
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = hooks.write_hook {
        hook(path)?;
    }
    #[cfg(any(test, feature = "test-hooks"))]
    let before_pub = hooks
        .before_publish_hook
        .as_deref()
        .map(|f| f as &dyn Fn(&Path));
    #[cfg(any(test, feature = "test-hooks"))]
    let during_pub = hooks
        .during_publish_hook
        .as_deref()
        .map(|f| f as &dyn Fn(&Path));

    if let Err(e) = settings.save_cancellable(
        path,
        gate,
        #[cfg(any(test, feature = "test-hooks"))]
        before_pub,
        #[cfg(any(test, feature = "test-hooks"))]
        during_pub,
    ) {
        if !matches!(e, Error::Cancelled) {
            log::warn!("failed to save settings.toml: {e}");
        }
        return Err(e);
    }
    Ok(settings)
}

fn run_save_session(
    path: &Path,
    session: &SessionState,
    gate: &SavePublishGate,
    #[cfg(any(test, feature = "test-hooks"))] hooks: &ConfigTestHooks,
) {
    if gate.is_cancelled() {
        return;
    }
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = hooks.write_hook
        && let Err(e) = hook(path)
    {
        log::warn!("failed to save session.toml: {e}");
        return;
    }
    #[cfg(any(test, feature = "test-hooks"))]
    let before_pub = hooks
        .before_publish_hook
        .as_deref()
        .map(|f| f as &dyn Fn(&Path));
    #[cfg(any(test, feature = "test-hooks"))]
    let during_pub = hooks
        .during_publish_hook
        .as_deref()
        .map(|f| f as &dyn Fn(&Path));

    match session.save_checked_cancellable(
        path,
        gate,
        #[cfg(any(test, feature = "test-hooks"))]
        before_pub,
        #[cfg(any(test, feature = "test-hooks"))]
        during_pub,
    ) {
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
        Err(Error::Cancelled) => {}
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
        worker
            .submit_startup_load(ConfigStartupRequest {
                override_paths: Some(paths.clone()),
                load_session: true,
            })
            .unwrap();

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
            Some(paths.session_path.clone()),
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
            ..ConfigTestHooks::default()
        };

        let mut worker = ConfigWorker::with_hooks(|| {}, Duration::from_millis(120), hooks);
        worker
            .submit_startup_load(ConfigStartupRequest {
                override_paths: Some(paths.clone()),
                load_session: true,
            })
            .unwrap();

        // Give worker a moment to enter the stalled hook.
        std::thread::sleep(Duration::from_millis(30));

        let t0 = Instant::now();
        let status = worker.shutdown_and_save(Some((
            Some(paths.session_path.clone()),
            SessionState::default(),
        )));
        let elapsed = t0.elapsed();
        assert_eq!(status, ShutdownSaveStatus::TimedOutSkipped);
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

    #[test]
    fn cancelled_read_via_cancel_synchronous_io_leaves_valid_file_untouched() {
        let _lock = crate::TEST_COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let dir = TempDir::new("cancel-read");
        let paths = ConfigPaths::in_dir(&dir.0);
        let valid_toml = "version = 1\nlang = \"ko\"\n";
        std::fs::write(&paths.settings_path, valid_toml).unwrap();

        let (read_end, _write_end) = qx_win::handle::create_blocking_pipe().unwrap();
        let read_end = Arc::new(read_end);
        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let entered_c = Arc::clone(&entered);
        let read_end_c = Arc::clone(&read_end);

        let hooks = ConfigTestHooks {
            read_hook: Some(Arc::new(move |_| {
                {
                    let (lock, cvar) = &*entered_c;
                    *lock.lock().unwrap() = true;
                    cvar.notify_all();
                }
                match read_end_c.read_one_byte() {
                    Ok(_) => Ok(()),
                    Err(e) => Err(Error::io("read_config", "pipe", e.code())),
                }
            })),
            ..ConfigTestHooks::default()
        };

        let mut worker = ConfigWorker::with_hooks(|| {}, Duration::from_millis(300), hooks);
        worker
            .submit_startup_load(ConfigStartupRequest {
                override_paths: Some(paths.clone()),
                load_session: false,
            })
            .unwrap();

        {
            let (lock, cvar) = &*entered;
            let mut started = lock.lock().unwrap();
            while !*started {
                started = cvar.wait(started).unwrap();
            }
        }
        std::thread::sleep(Duration::from_millis(20));

        // Shutdown cancels the blocking Win32 read via CancelSynchronousIo.
        let status = worker.shutdown_and_save(None);
        assert_eq!(status, ShutdownSaveStatus::Completed);
        drop(worker);
        drop(read_end);
        drop(_write_end);

        // The valid settings.toml must NEVER have been moved aside to `.bad`.
        assert!(paths.settings_path.is_file());
        assert_eq!(
            std::fs::read_to_string(&paths.settings_path).unwrap(),
            valid_toml
        );
        assert!(!dir.0.join("settings.toml.bad").exists());
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn stalled_save_before_publish_is_cancelled_and_original_bytes_survive() {
        let _lock = crate::TEST_COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let dir = TempDir::new("save-pre-pub");
        let paths = ConfigPaths::in_dir(&dir.0);
        let original = "version = 1\nlayout = \"four\"\n";
        std::fs::write(&paths.session_path, original).unwrap();

        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);

        let hooks = ConfigTestHooks {
            before_publish_hook: Some(Arc::new(move |_| {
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
            })),
            ..ConfigTestHooks::default()
        };

        let mut worker = ConfigWorker::with_hooks(|| {}, Duration::from_millis(120), hooks);
        let status = worker.shutdown_and_save(Some((
            Some(paths.session_path.clone()),
            SessionState {
                layout: crate::LayoutMode::Single,
                ..SessionState::default()
            },
        )));
        assert_eq!(status, ShutdownSaveStatus::TimedOutSkipped);
        assert!(
            *entered.0.lock().unwrap(),
            "save must have reached pre-publish hook"
        );

        // Release the stalled save: it MUST see Cancelled and abort without committing!
        {
            let (lock, cvar) = &*release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && qx_win::LiveCounters::snapshot() != before {
            std::thread::sleep(Duration::from_millis(10));
        }

        // Original bytes must survive untouched and no leftover `.tmp` files remain.
        assert_eq!(
            std::fs::read_to_string(&paths.session_path).unwrap(),
            original
        );
        let leftover_tmps: Vec<_> = std::fs::read_dir(&dir.0)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "temp file must be cleaned up on cancel"
        );
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn stalled_save_past_point_of_no_return_reports_unknown_outcome() {
        let _lock = crate::TEST_COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let dir = TempDir::new("save-in-pub");
        let paths = ConfigPaths::in_dir(&dir.0);
        std::fs::write(&paths.session_path, "version = 1\nlayout = \"four\"\n").unwrap();

        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let release_c = Arc::clone(&release);

        let hooks = ConfigTestHooks {
            during_publish_hook: Some(Arc::new(move |_| {
                let (lock, cvar) = &*release_c;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cvar.wait(open).unwrap();
                }
            })),
            ..ConfigTestHooks::default()
        };

        let mut worker = ConfigWorker::with_hooks(|| {}, Duration::from_millis(120), hooks);
        let status = worker.shutdown_and_save(Some((
            Some(paths.session_path.clone()),
            SessionState {
                layout: crate::LayoutMode::Single,
                ..SessionState::default()
            },
        )));
        assert_eq!(
            status,
            ShutdownSaveStatus::TimedOutOutcomeUnknown,
            "save timed out past point of no return must report unknown outcome, not skipped"
        );

        {
            let (lock, cvar) = &*release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && qx_win::LiveCounters::snapshot() != before {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn spawn_failure_returns_error_and_allows_retry_and_exit_save() {
        let _lock = crate::TEST_COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let dir = TempDir::new("spawn-fail");
        let paths = ConfigPaths::in_dir(&dir.0);

        let fail_flag = Arc::new(AtomicBool::new(true));
        let fail_c = Arc::clone(&fail_flag);
        let hooks = ConfigTestHooks {
            fail_spawn: Some(Arc::new(move || fail_c.load(Ordering::Acquire))),
            ..ConfigTestHooks::default()
        };

        let mut worker = ConfigWorker::with_hooks(|| {}, Duration::from_millis(300), hooks);
        assert!(
            worker
                .submit_startup_load(ConfigStartupRequest {
                    override_paths: Some(paths.clone()),
                    load_session: true,
                })
                .is_err()
        );
        assert!(
            worker
                .submit_save_settings(Some(paths.settings_path.clone()), Settings::default())
                .is_err()
        );

        // Once thread creation succeeds again, retry + exit save must work cleanly.
        fail_flag.store(false, Ordering::Release);
        worker
            .submit_save_settings(
                Some(paths.settings_path.clone()),
                Settings {
                    lang: crate::Lang::Ko,
                    ..Settings::default()
                },
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saved_ok = false;
        while Instant::now() < deadline {
            if let Some(ConfigEvent::SettingsSaved { result: Ok(s), .. }) = worker.try_recv() {
                assert_eq!(s.lang, crate::Lang::Ko);
                saved_ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(saved_ok);

        let status = worker.shutdown_and_save(Some((
            Some(paths.session_path.clone()),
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
}

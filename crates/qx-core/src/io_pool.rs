//! Fixed background I/O pool for off-UI-thread directory enumeration with reliable cancellation,
//! per-server network/remote-drive admission, immediate self-reaping, and bounded shutdown
//! (docs/architecture.md §2.2).

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use qx_win::fs::{
    DIR_BUFFER_U64_LEN, DirBatchEvent, EnumStatus, enumerate_directory_batches, final_path_of,
    open_directory_for_listing, open_directory_for_watch, stat_entry_with_name,
};
use qx_win::{OwnedThread, WinError, WinHandle};

use crate::file_ops::{VerifiedIdentity, snapshot_items_identities_cancellable};
#[cfg(any(test, feature = "test-hooks"))]
use crate::watcher::WatchOpenHook;
use crate::{DeltaUpdate, Error, Listing, Watch, WatchRegistrar, WidePath};

/// Default maximum concurrent local I/O workers (1 permanent + 1 elastic on-demand worker that
/// self-reaps when idle so idle process thread count stays within budget B6 <= 6).
pub const DEFAULT_IO_WORKERS: usize = 2;

/// Idle duration after which an elastic burst local worker self-reaps cleanly.
const ELASTIC_LOCAL_IDLE_TIMEOUT: Duration = Duration::from_millis(1_000);

/// Maximum concurrent network/remote-drive workers across distinct servers (at most 1 per server,
/// capped at 4 total per docs/architecture.md §2.2).
pub const MAX_NETWORK_WORKERS: usize = 4;

/// Folders smaller than this threshold are delivered as one complete listing so they never flicker.
const STREAMING_THRESHOLD_ENTRIES: usize = 5_000;

/// Minimum interval between incremental UI batch notifications for large or slow folders.
const BATCH_INTERVAL: Duration = Duration::from_millis(50);

/// Maximum time `IoPool::drop` waits for any worker (local or network) stuck in an uninterruptible
/// kernel call before detaching it so app shutdown never hangs forever.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(250);

/// Initial and maximum backoff for the per-job cancel-retry helper.
///
/// The helper stays armed with exponential backoff until `ActiveJobGuard` notifies `left_job`
/// (it never gives up while the job can still enter or remain in a blocking kernel call).
const CANCEL_RETRY_INITIAL_BACKOFF: Duration = Duration::from_millis(2);
const CANCEL_RETRY_MAX_BACKOFF: Duration = Duration::from_millis(250);

/// Win32 `ERROR_SEM_TIMEOUT` used when all network worker slots are busy with stalled servers.
const ERROR_SEM_TIMEOUT: u32 = 121;

struct CancelInner {
    /// Holds the executing worker's thread handle ONLY while THIS specific job is active.
    /// Guarded by a `Mutex` so `cancel()` cannot race with job completion and cancel a later
    /// unrelated job on the same worker thread.
    active_thread: Option<Arc<WinHandle>>,
    /// Ensures at most one per-job cancel-retry helper runs for this token.
    retry_active: bool,
}

struct CancelState {
    cancelled: AtomicBool,
    inner: Mutex<CancelInner>,
    left_job: Condvar,
    max_retry_backoff: Duration,
    retry_attempts: AtomicUsize,
}

/// Cancellation handle returned for every queued load job.
#[derive(Clone)]
pub struct CancelToken {
    state: Arc<CancelState>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::with_max_retry_backoff(CANCEL_RETRY_MAX_BACKOFF)
    }

    fn with_max_retry_backoff(max_retry_backoff: Duration) -> Self {
        Self {
            state: Arc::new(CancelState {
                cancelled: AtomicBool::new(false),
                inner: Mutex::new(CancelInner {
                    active_thread: None,
                    retry_active: false,
                }),
                left_job: Condvar::new(),
                max_retry_backoff,
                retry_attempts: AtomicUsize::new(0),
            }),
        }
    }

    /// Marks this job cancelled and issues `CancelSynchronousIo` if a worker is currently running
    /// this job.
    ///
    /// If `CancelSynchronousIo` reports `Ok(false)` (`ERROR_NOT_FOUND`, meaning cancel landed in
    /// the narrow window between the worker's flag check and entering the blocking kernel call),
    /// spawns a self-reaping per-job retry helper that stays armed with exponential backoff until
    /// this specific job leaves its blocking call (`left_job`).
    pub fn cancel(&self) {
        let spawn_retry = {
            let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            self.state.cancelled.store(true, Ordering::Release);
            let mut need_retry = false;
            if let Some(ref thread_handle) = inner.active_thread {
                match thread_handle.cancel_synchronous_io() {
                    Ok(true) => {}
                    Ok(false) => {
                        // Cancel landed before the blocking kernel call started (or between calls):
                        // stay armed with backoff until this specific job exits its blocking call.
                        if !inner.retry_active {
                            inner.retry_active = true;
                            need_retry = true;
                        }
                    }
                    Err(err) => {
                        log::warn!("CancelSynchronousIo failed during job cancellation: {err}");
                    }
                }
            }
            need_retry
        };

        if spawn_retry {
            spawn_cancel_retry_helper(Arc::clone(&self.state));
        }
    }

    /// Re-issues `CancelSynchronousIo` once if this job is still active on a worker thread.
    /// Returns `true` if the job is still registered on a worker.
    pub fn retry_cancel_io(&self) -> bool {
        let inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref thread_handle) = inner.active_thread {
            if let Err(err) = thread_handle.cancel_synchronous_io() {
                log::warn!("CancelSynchronousIo retry failed: {err}");
            }
            true
        } else {
            false
        }
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn retry_attempts(&self) -> usize {
        self.state.retry_attempts.load(Ordering::Acquire)
    }

    fn flag(&self) -> &AtomicBool {
        &self.state.cancelled
    }

    /// Registers `worker_thread` as actively executing this job. Returns `None` if already cancelled.
    fn enter_worker(&self, worker_thread: Option<&Arc<WinHandle>>) -> Option<ActiveJobGuard<'_>> {
        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if self.state.cancelled.load(Ordering::Acquire) {
            return None;
        }
        inner.active_thread = worker_thread.cloned();
        drop(inner);
        Some(ActiveJobGuard { state: &self.state })
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

struct ActiveJobGuard<'a> {
    state: &'a CancelState,
}

impl Drop for ActiveJobGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.active_thread = None;
        self.state.left_job.notify_all();
    }
}

/// Spawns a self-reaping per-job cancel-retry helper that stays armed with exponential backoff
/// while `state.inner.active_thread` remains `Some`, exiting immediately once the job leaves its
/// blocking call (`left_job`) so a delayed worker can never enter blocking I/O uncancellably.
fn spawn_cancel_retry_helper(state: Arc<CancelState>) {
    let handle_slot: Arc<Mutex<Option<OwnedThread<()>>>> = Arc::new(Mutex::new(None));
    let handle_slot_worker = Arc::clone(&handle_slot);
    let mut slot_guard = handle_slot.lock().unwrap_or_else(|e| e.into_inner());

    let state_worker = Arc::clone(&state);
    let res = OwnedThread::spawn("qx-cancel-retry", move || {
        struct RetryResetGuard(Arc<CancelState>);
        impl Drop for RetryResetGuard {
            fn drop(&mut self) {
                let mut inner = self.0.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.retry_active = false;
            }
        }
        let _reset = RetryResetGuard(Arc::clone(&state_worker));

        let max_backoff = state_worker
            .max_retry_backoff
            .max(CANCEL_RETRY_INITIAL_BACKOFF);
        let mut backoff = CANCEL_RETRY_INITIAL_BACKOFF.min(max_backoff);

        let mut inner = state_worker.inner.lock().unwrap_or_else(|e| e.into_inner());
        while inner.active_thread.is_some() {
            let (next, _) = state_worker
                .left_job
                .wait_timeout(inner, backoff)
                .unwrap_or_else(|e| e.into_inner());
            inner = next;

            let Some(ref handle) = inner.active_thread else {
                break;
            };
            state_worker.retry_attempts.fetch_add(1, Ordering::AcqRel);
            match handle.cancel_synchronous_io() {
                Ok(true) => {
                    // Kernel I/O was aborted; wait briefly for the worker to unwind and clear
                    // `active_thread`, staying armed in case another blocking call starts.
                    backoff = CANCEL_RETRY_INITIAL_BACKOFF.min(max_backoff);
                    let (next, _) = state_worker
                        .left_job
                        .wait_timeout(inner, Duration::from_millis(25).min(max_backoff))
                        .unwrap_or_else(|e| e.into_inner());
                    inner = next;
                }
                Ok(false) => {
                    // Still pre-syscall; back off exponentially but NEVER give up until `left_job`.
                    backoff = backoff.saturating_mul(2).min(max_backoff);
                }
                Err(err) => {
                    log::warn!("CancelSynchronousIo retry helper error: {err}");
                    break;
                }
            }
        }
        drop(inner);

        // Close our own JoinHandle right before returning so the OS frees it immediately on exit.
        if let Some(self_t) = handle_slot_worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            self_t.finish_self();
        }
    });

    match res {
        Ok(thread) => {
            *slot_guard = Some(thread);
        }
        Err(err) => {
            log::warn!("failed to spawn cancel-retry helper: {err}");
            let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.retry_active = false;
        }
    }
}

/// Events posted from the I/O pool back to the UI thread (or test harness).
#[derive(Debug)]
pub enum LoadEvent {
    /// Incremental batch for large (>= 5,000 entries) or slow folders.
    Batch {
        pane_id: usize,
        generation: u64,
        chunk: Listing,
        is_first: bool,
    },
    /// Final listing or final chunk signaling load completion.
    Complete {
        pane_id: usize,
        generation: u64,
        chunk: Listing,
        /// False when this event carries the entire folder; true when preceded by `Batch` events.
        was_streamed: bool,
    },
    /// Folder enumeration failed with a normal I/O error (never a panic).
    Error {
        pane_id: usize,
        generation: u64,
        error: Error,
    },
    /// Watcher handle armed on `qx-watcher` BEFORE baseline enumeration starts (§2.4).
    WatchArmed {
        pane_id: usize,
        generation: u64,
        watch: Watch,
    },
    /// Watcher-triggered delta stat results for specific filenames in the current folder.
    Delta {
        pane_id: usize,
        generation: u64,
        delta_seq: u64,
        updates: Vec<DeltaUpdate>,
    },
    /// Off-UI-thread verified identity snapshot completed for a selection action (§3).
    SelectionCaptured {
        pane_id: usize,
        request_id: u64,
        identities: Vec<Option<VerifiedIdentity>>,
    },
    /// Load was cancelled because the pane navigated away or closed.
    Cancelled { pane_id: usize, generation: u64 },
}

enum JobKind {
    Enumerate {
        watch_registrar: Option<WatchRegistrar>,
    },
    DeltaStat {
        delta_seq: u64,
        names: Vec<Vec<u16>>,
    },
    CaptureSelection {
        request_id: u64,
        verified_local_dir: Option<Vec<u16>>,
        names: Vec<Vec<u16>>,
    },
}

struct LoadJob {
    pane_id: usize,
    generation: u64,
    path: WidePath,
    kind: JobKind,
    cancel: CancelToken,
}

struct SharedQueue {
    jobs: Mutex<QueueInner>,
    wake: Condvar,
    #[cfg(test)]
    idle_cv: Condvar,
}

struct QueueInner {
    pending: VecDeque<LoadJob>,
    active_tokens: Vec<CancelToken>,
    idle_local_workers: usize,
    starting_local_workers: usize,
    live_local_workers: usize,
    shutdown: bool,
}

struct LocalWorkerSlot {
    done: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<OwnedThread<()>>,
}

struct ElasticWorkerSlot {
    id: u64,
    done: (Mutex<bool>, Condvar),
    handle: Mutex<Option<OwnedThread<()>>>,
}

struct NetWorkerSlot {
    id: u64,
    done: (Mutex<bool>, Condvar),
    handle: Mutex<Option<OwnedThread<()>>>,
}

/// Per-server network worker admission entry (at most 1 outstanding worker per server,
/// capped at `MAX_NETWORK_WORKERS` across distinct servers per docs/architecture.md §2.2).
struct NetWorkerEntry {
    slot: Arc<NetWorkerSlot>,
    server_key: Vec<u16>,
    current_cancel: CancelToken,
    /// FIFO queue of pending requests for this server with at most ONE pending job per `pane_id`.
    /// A new request from the same pane replaces only that pane's superseded pending job; requests
    /// from distinct panes are all served in order by this server's single worker.
    pending: VecDeque<LoadJob>,
}

type WakeCallback = Arc<dyn Fn() + Send + Sync>;

#[cfg(any(test, feature = "test-hooks"))]
pub type BatchHook = Arc<dyn Fn(usize, u64) + Send + Sync>;

#[cfg(any(test, feature = "test-hooks"))]
pub type OpenHook =
    Arc<dyn Fn(&WidePath, &CancelToken) -> Option<Result<WinHandle, WinError>> + Send + Sync>;

#[cfg(any(test, feature = "test-hooks"))]
pub type DeltaStatHook = Arc<dyn Fn(usize, u64, u64) + Send + Sync>;

/// Replaces the local-volume decision for an opened folder; gets the handle's final path.
#[cfg(any(test, feature = "test-hooks"))]
pub type LocalHook = Arc<dyn Fn(&[u16]) -> Option<bool> + Send + Sync>;

/// Invoked on the I/O worker executing `JobKind::CaptureSelection` with `(request_id, thread_id)`.
#[cfg(any(test, feature = "test-hooks"))]
pub type CaptureHook = Arc<dyn Fn(u64, std::thread::ThreadId) + Send + Sync>;

/// Optional hooks for deterministic debug/test control of opens, watch opens, deltas, and batches.
/// Never compiled in release builds (enforced by `compile_error!`).
#[cfg(any(test, feature = "test-hooks"))]
#[derive(Clone, Default)]
pub struct IoTestHooks {
    pub batch_hook: Option<BatchHook>,
    pub open_hook: Option<OpenHook>,
    pub watch_open_hook: Option<WatchOpenHook>,
    pub delta_stat_hook: Option<DeltaStatHook>,
    pub local_hook: Option<LocalHook>,
    pub capture_hook: Option<CaptureHook>,
}

#[derive(Clone)]
struct TestHooks {
    #[cfg(any(test, feature = "test-hooks"))]
    batch_hook: Option<BatchHook>,
    #[cfg(any(test, feature = "test-hooks"))]
    open_hook: Option<OpenHook>,
    #[cfg(any(test, feature = "test-hooks"))]
    watch_open_hook: Option<WatchOpenHook>,
    #[cfg(any(test, feature = "test-hooks"))]
    delta_stat_hook: Option<DeltaStatHook>,
    #[cfg(any(test, feature = "test-hooks"))]
    local_hook: Option<LocalHook>,
    #[cfg(any(test, feature = "test-hooks"))]
    capture_hook: Option<CaptureHook>,
    max_retry_backoff: Duration,
}

impl Default for TestHooks {
    fn default() -> Self {
        Self {
            #[cfg(any(test, feature = "test-hooks"))]
            batch_hook: None,
            #[cfg(any(test, feature = "test-hooks"))]
            open_hook: None,
            #[cfg(any(test, feature = "test-hooks"))]
            watch_open_hook: None,
            #[cfg(any(test, feature = "test-hooks"))]
            delta_stat_hook: None,
            #[cfg(any(test, feature = "test-hooks"))]
            local_hook: None,
            #[cfg(any(test, feature = "test-hooks"))]
            capture_hook: None,
            max_retry_backoff: CANCEL_RETRY_MAX_BACKOFF,
        }
    }
}

/// Fixed-size local worker pool + per-server capped self-reaping network workers.
///
/// Local folders run on fixed local workers; UNC shares and mapped network drives (`DRIVE_REMOTE`)
/// get at most 1 outstanding worker per server, capped at `MAX_NETWORK_WORKERS` (4) total across
/// distinct servers. Completed network workers self-reap immediately on completion. On drop, all
/// workers (local and network) are cancelled and awaited with a bounded timeout so app shutdown
/// never hangs on an uninterruptible kernel call regardless of path form.
pub struct IoPool {
    queue: Arc<SharedQueue>,
    workers: Vec<LocalWorkerSlot>,
    max_local_workers: usize,
    elastic_idle_timeout: Duration,
    elastic_workers: Arc<Mutex<Vec<Arc<ElasticWorkerSlot>>>>,
    next_elastic_id: AtomicU64,
    net_workers: Arc<Mutex<Vec<NetWorkerEntry>>>,
    next_net_id: AtomicU64,
    tx: mpsc::Sender<LoadEvent>,
    notify_ui: WakeCallback,
    rx: mpsc::Receiver<LoadEvent>,
    hooks: TestHooks,
}

impl IoPool {
    /// Creates an I/O pool with 1 permanent local thread and up to `worker_count - 1` elastic
    /// on-demand local workers (self-reaping after 1 s idle so idle thread count stays within B6).
    pub fn new(
        worker_count: usize,
        notify_ui: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        let max_w = worker_count.max(1);
        Self::build(
            1,
            max_w,
            ELASTIC_LOCAL_IDLE_TIMEOUT,
            Arc::new(notify_ui),
            TestHooks::default(),
            OwnedThread::spawn,
        )
    }

    /// Creates an I/O pool with custom test hooks (debug/test only; forbidden in release builds).
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn with_hooks(
        worker_count: usize,
        notify_ui: impl Fn() + Send + Sync + 'static,
        hooks: IoTestHooks,
    ) -> Result<Self, Error> {
        let max_w = worker_count.max(1);
        Self::build(
            1,
            max_w,
            ELASTIC_LOCAL_IDLE_TIMEOUT,
            Arc::new(notify_ui),
            TestHooks {
                batch_hook: hooks.batch_hook,
                open_hook: hooks.open_hook,
                watch_open_hook: hooks.watch_open_hook,
                delta_stat_hook: hooks.delta_stat_hook,
                local_hook: hooks.local_hook,
                capture_hook: hooks.capture_hook,
                ..TestHooks::default()
            },
            OwnedThread::spawn,
        )
    }

    /// Creates an I/O pool with a custom `OpenHook` for end-to-end stalled-network testing.
    ///
    /// Compiled only in tests or with the debug-only `test-hooks` Cargo feature.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn with_open_hook(
        worker_count: usize,
        notify_ui: impl Fn() + Send + Sync + 'static,
        open_hook: OpenHook,
    ) -> Result<Self, Error> {
        Self::with_hooks(
            worker_count,
            notify_ui,
            IoTestHooks {
                open_hook: Some(open_hook),
                ..IoTestHooks::default()
            },
        )
    }

    fn build<S>(
        fixed_workers: usize,
        max_local_workers: usize,
        elastic_idle_timeout: Duration,
        notify_ui: WakeCallback,
        hooks: TestHooks,
        mut spawner: S,
    ) -> Result<Self, Error>
    where
        S: FnMut(String, Box<dyn FnOnce() + Send + 'static>) -> io::Result<OwnedThread<()>>,
    {
        let count = fixed_workers.max(1);
        let max_local = max_local_workers.max(count);
        let queue = Arc::new(SharedQueue {
            jobs: Mutex::new(QueueInner {
                pending: VecDeque::new(),
                active_tokens: Vec::new(),
                idle_local_workers: 0,
                starting_local_workers: 0,
                live_local_workers: count,
                shutdown: false,
            }),
            wake: Condvar::new(),
            #[cfg(test)]
            idle_cv: Condvar::new(),
        });
        let (tx, rx) = mpsc::channel::<LoadEvent>();
        let mut workers = Vec::with_capacity(count);

        for i in 0..count {
            let q = Arc::clone(&queue);
            let tx_i = tx.clone();
            let notify_i = Arc::clone(&notify_ui);
            let hooks_i = hooks.clone();
            let done = Arc::new((Mutex::new(false), Condvar::new()));
            let done_w = Arc::clone(&done);
            let name = format!("qx-io-{i}");
            let spawn_res = spawner(
                name.clone(),
                Box::new(move || {
                    worker_loop(&q, &tx_i, &notify_i, &hooks_i);
                    let (lock, cvar) = &*done_w;
                    let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
                    *finished = true;
                    cvar.notify_all();
                }),
            );
            match spawn_res {
                Ok(thread) => workers.push(LocalWorkerSlot {
                    done,
                    thread: Some(thread),
                }),
                Err(e) => {
                    // Signal shutdown and wake any already-spawned workers BEFORE dropping
                    // `workers` (otherwise `OwnedThread::drop` would block forever in `join()`).
                    {
                        let mut guard = queue.jobs.lock().unwrap_or_else(|p| p.into_inner());
                        guard.shutdown = true;
                        queue.wake.notify_all();
                    }
                    workers.clear();
                    return Err(Error::io(
                        "spawn_io_worker",
                        name,
                        e.raw_os_error().unwrap_or(1) as u32,
                    ));
                }
            }
        }

        Ok(Self {
            queue,
            workers,
            max_local_workers: max_local,
            elastic_idle_timeout,
            elastic_workers: Arc::new(Mutex::new(Vec::new())),
            next_elastic_id: AtomicU64::new(1),
            net_workers: Arc::new(Mutex::new(Vec::new())),
            next_net_id: AtomicU64::new(1),
            tx,
            notify_ui,
            rx,
            hooks,
        })
    }

    /// Queues a directory load for `pane_id` at `generation` and returns its `CancelToken`.
    ///
    /// UNC paths and mapped network drives (`DRIVE_REMOTE`) are admitted per server (at most 1
    /// worker per server, capped at `MAX_NETWORK_WORKERS` across distinct servers) so one stalled
    /// server can never exhaust all network slots or block local folders.
    pub fn submit(&self, pane_id: usize, generation: u64, path: WidePath) -> CancelToken {
        self.submit_with_watch(pane_id, generation, path, None)
    }

    /// Queues a directory load for `pane_id` at `generation`, optionally opening and arming its
    /// change watch on `watch_registrar` BEFORE baseline enumeration begins (preventing missed
    /// changes between enumeration and watch arming, and keeping slow opens off `qx-watcher`).
    pub fn submit_with_watch(
        &self,
        pane_id: usize,
        generation: u64,
        path: WidePath,
        watch_registrar: Option<WatchRegistrar>,
    ) -> CancelToken {
        self.submit_kind(
            pane_id,
            generation,
            path,
            JobKind::Enumerate { watch_registrar },
        )
    }

    /// Queues a watcher-driven delta stat batch for `names` inside `dir_path` on the I/O pool,
    /// tagged with `delta_seq` so the UI drops any stale out-of-order results.
    pub fn submit_delta(
        &self,
        pane_id: usize,
        generation: u64,
        delta_seq: u64,
        dir_path: WidePath,
        names: Vec<Vec<u16>>,
    ) -> CancelToken {
        self.submit_kind(
            pane_id,
            generation,
            dir_path,
            JobKind::DeltaStat { delta_seq, names },
        )
    }

    /// Captures verified parent/item File IDs for `names` inside `parent_path` on an I/O worker
    /// thread so the UI thread never performs synchronous filesystem opens or metadata queries.
    pub fn submit_identity_capture(
        &self,
        pane_id: usize,
        request_id: u64,
        parent_path: WidePath,
        verified_local_dir: Option<Vec<u16>>,
        names: Vec<Vec<u16>>,
    ) -> CancelToken {
        // `u64::MAX` never matches a pane generation, so a stray `Cancelled`/`Error` for this job
        // cannot reset the pane's own load state.
        self.submit_kind(
            pane_id,
            u64::MAX,
            parent_path,
            JobKind::CaptureSelection {
                request_id,
                verified_local_dir,
                names,
            },
        )
    }

    fn submit_kind(
        &self,
        pane_id: usize,
        generation: u64,
        path: WidePath,
        kind: JobKind,
    ) -> CancelToken {
        let cancel = CancelToken::with_max_retry_backoff(self.hooks.max_retry_backoff);
        if let Some(server_key) = path.network_server_key() {
            self.submit_network(pane_id, generation, path, kind, cancel.clone(), server_key);
            return cancel;
        }
        let job = LoadJob {
            pane_id,
            generation,
            path,
            kind,
            cancel: cancel.clone(),
        };
        let should_spawn_elastic = {
            let mut guard = self.queue.jobs.lock().unwrap_or_else(|e| e.into_inner());
            guard.pending.push_back(job);
            // Decide elastic spawn strictly from queued demand vs available idle capacity under
            // the same lock so two rapid submissions before a sleeping worker wakes still trigger
            // the burst worker.
            let idle_capacity = guard
                .idle_local_workers
                .saturating_add(guard.starting_local_workers);
            let need_more = !guard.shutdown
                && guard.pending.len() > idle_capacity
                && guard.live_local_workers < self.max_local_workers;
            if need_more {
                guard.live_local_workers += 1;
                guard.starting_local_workers += 1;
            }
            self.queue.wake.notify_one();
            need_more
        };
        if should_spawn_elastic {
            self.spawn_elastic_local_worker();
        }
        cancel
    }

    fn spawn_elastic_local_worker(&self) {
        let id = self.next_elastic_id.fetch_add(1, Ordering::Relaxed);
        let slot = Arc::new(ElasticWorkerSlot {
            id,
            done: (Mutex::new(false), Condvar::new()),
            handle: Mutex::new(None),
        });
        let slot_w = Arc::clone(&slot);
        let elastic_ref = Arc::clone(&self.elastic_workers);
        let queue = Arc::clone(&self.queue);
        let tx = self.tx.clone();
        let notify = Arc::clone(&self.notify_ui);
        let hooks = self.hooks.clone();
        let idle_timeout = self.elastic_idle_timeout;

        let mut list_guard = self
            .elastic_workers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut handle_guard = slot.handle.lock().unwrap_or_else(|e| e.into_inner());
        let name = format!("qx-io-burst-{id}");
        match OwnedThread::spawn(name, move || {
            struct ElasticDoneGuard(Arc<ElasticWorkerSlot>);
            impl Drop for ElasticDoneGuard {
                fn drop(&mut self) {
                    let (lock, cvar) = &self.0.done;
                    let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
                    *finished = true;
                    cvar.notify_all();
                }
            }
            let _done_guard = ElasticDoneGuard(Arc::clone(&slot_w));

            elastic_worker_loop(&queue, &tx, &notify, &hooks, idle_timeout);

            {
                let mut list = elastic_ref.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(pos) = list.iter().position(|s| s.id == slot_w.id) {
                    list.swap_remove(pos);
                }
            }
            if let Some(self_t) = slot_w
                .handle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                self_t.finish_self();
            }
        }) {
            Ok(thread) => {
                *handle_guard = Some(thread);
                drop(handle_guard);
                list_guard.push(slot);
            }
            Err(err) => {
                drop(handle_guard);
                drop(list_guard);
                let mut guard = self.queue.jobs.lock().unwrap_or_else(|e| e.into_inner());
                guard.live_local_workers = guard.live_local_workers.saturating_sub(1);
                guard.starting_local_workers = guard.starting_local_workers.saturating_sub(1);
                log::warn!("failed to spawn elastic local I/O worker: {err}");
            }
        }
    }

    /// Removes and cancels any queued pending requests belonging to `pane_id` (and prunes any
    /// already-cancelled pending entries) across both local and per-server network queues.
    ///
    /// Called when a pane closes so stalled servers never accumulate stale pending entries for
    /// closed panes.
    pub fn cancel_pane(&self, pane_id: usize) {
        let mut dropped = Vec::new();
        {
            let mut entries = self.net_workers.lock().unwrap_or_else(|e| e.into_inner());
            for entry in entries.iter_mut() {
                let mut i = 0;
                while i < entry.pending.len() {
                    if entry.pending[i].pane_id == pane_id || entry.pending[i].cancel.is_cancelled()
                    {
                        if let Some(old) = entry.pending.remove(i) {
                            dropped.push(old);
                        }
                    } else {
                        i += 1;
                    }
                }
            }
        }
        {
            let mut guard = self.queue.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let mut i = 0;
            while i < guard.pending.len() {
                if guard.pending[i].pane_id == pane_id || guard.pending[i].cancel.is_cancelled() {
                    if let Some(old) = guard.pending.remove(i) {
                        dropped.push(old);
                    }
                } else {
                    i += 1;
                }
            }
        }
        for old in dropped {
            old.cancel.cancel();
            send_event(
                &self.tx,
                &self.notify_ui,
                dropped_event(old.pane_id, old.generation, &old.kind),
            );
        }
    }

    fn submit_network(
        &self,
        pane_id: usize,
        generation: u64,
        path: WidePath,
        kind: JobKind,
        cancel: CancelToken,
        server_key: Vec<u16>,
    ) {
        let mut entries = self.net_workers.lock().unwrap_or_else(|e| e.into_inner());

        // Per-server admission (§2.2): if this server already has an outstanding worker, first
        // prune any already-cancelled pending entries (e.g. from closed panes), then queue at
        // most one pending request per live pane (replacing only the same pane's superseded job).
        if let Some(existing) = entries.iter_mut().find(|e| e.server_key == server_key) {
            let mut dropped = Vec::new();
            let mut i = 0;
            while i < existing.pending.len() {
                if existing.pending[i].cancel.is_cancelled() {
                    if let Some(old) = existing.pending.remove(i) {
                        dropped.push(old);
                    }
                } else {
                    i += 1;
                }
            }

            let is_capture = matches!(kind, JobKind::CaptureSelection { .. });
            let new_job = LoadJob {
                pane_id,
                generation,
                path,
                kind,
                cancel,
            };
            // Selection captures are never superseded: each one has a UI action waiting on it.
            if let Some(slot) = existing.pending.iter_mut().find(|j| {
                !is_capture
                    && j.pane_id == pane_id
                    && !matches!(j.kind, JobKind::CaptureSelection { .. })
            }) {
                // Never let a watcher delta overwrite a full folder enumeration for the same pane.
                if matches!(slot.kind, JobKind::Enumerate { .. })
                    && matches!(new_job.kind, JobKind::DeltaStat { .. })
                {
                    drop(entries);
                    return;
                }
                dropped.push(std::mem::replace(slot, new_job));
            } else {
                existing.pending.push_back(new_job);
            }
            drop(entries);
            for old_pending in dropped {
                old_pending.cancel.cancel();
                send_event(
                    &self.tx,
                    &self.notify_ui,
                    dropped_event(
                        old_pending.pane_id,
                        old_pending.generation,
                        &old_pending.kind,
                    ),
                );
            }
            return;
        }

        // Different server: enforce the 4-worker cap across distinct servers.
        if entries.len() >= MAX_NETWORK_WORKERS {
            drop(entries);
            if matches!(kind, JobKind::CaptureSelection { .. }) {
                send_event(
                    &self.tx,
                    &self.notify_ui,
                    dropped_event(pane_id, generation, &kind),
                );
                return;
            }
            let err = Error::io("open_network", path.to_lossy_utf8(), ERROR_SEM_TIMEOUT);
            log::warn!("network worker cap ({MAX_NETWORK_WORKERS} servers) reached: {err}");
            send_event(
                &self.tx,
                &self.notify_ui,
                LoadEvent::Error {
                    pane_id,
                    generation,
                    error: err,
                },
            );
            return;
        }

        let id = self.next_net_id.fetch_add(1, Ordering::Relaxed);
        let slot = Arc::new(NetWorkerSlot {
            id,
            done: (Mutex::new(false), Condvar::new()),
            handle: Mutex::new(None),
        });

        let slot_worker = Arc::clone(&slot);
        let net_workers_ref = Arc::clone(&self.net_workers);
        let tx = self.tx.clone();
        let notify = Arc::clone(&self.notify_ui);
        let hooks = self.hooks.clone();
        let capture_reply = matches!(kind, JobKind::CaptureSelection { .. })
            .then(|| dropped_event(pane_id, generation, &kind));
        let first_job = LoadJob {
            pane_id,
            generation,
            path,
            kind,
            cancel: cancel.clone(),
        };

        // Hold `slot.handle` across `OwnedThread::spawn` so the worker cannot finish and look for
        // its own handle before we store it.
        let mut handle_guard = slot.handle.lock().unwrap_or_else(|e| e.into_inner());
        let name = format!("qx-net-{pane_id}-{generation}");
        match OwnedThread::spawn(name.clone(), move || {
            struct NetDoneGuard(Arc<NetWorkerSlot>);
            impl Drop for NetDoneGuard {
                fn drop(&mut self) {
                    let (lock, cvar) = &self.0.done;
                    let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
                    *finished = true;
                    cvar.notify_all();
                }
            }
            let _done_guard = NetDoneGuard(Arc::clone(&slot_worker));

            let self_thread = match WinHandle::open_current_thread() {
                Ok(h) => Some(Arc::new(h)),
                Err(e) => {
                    log::warn!("OpenThread for network worker failed: {e}");
                    None
                }
            };
            let mut buf = vec![0u64; DIR_BUFFER_U64_LEN];
            let mut current_job = first_job;

            loop {
                execute_job(
                    current_job,
                    self_thread.as_ref(),
                    &mut buf,
                    &tx,
                    &notify,
                    &hooks,
                );

                // Under the `net_workers` lock, either pop the next queued per-pane job for this
                // same server or atomically remove our slot and exit.
                let next_job = {
                    let mut list = net_workers_ref.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(pos) = list.iter().position(|e| e.slot.id == slot_worker.id) {
                        if let Some(next) = list[pos].pending.pop_front() {
                            list[pos].current_cancel = next.cancel.clone();
                            Some(next)
                        } else {
                            list.swap_remove(pos);
                            None
                        }
                    } else {
                        // Pool is shutting down (`IoPool::drop` already drained `list`).
                        None
                    }
                };
                match next_job {
                    Some(next) => current_job = next,
                    None => break,
                }
            }

            drop(self_thread);
            if let Some(self_t) = slot_worker
                .handle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                self_t.finish_self();
            }
        }) {
            Ok(thread) => {
                *handle_guard = Some(thread);
                drop(handle_guard);
                entries.push(NetWorkerEntry {
                    slot,
                    server_key,
                    current_cancel: cancel,
                    pending: VecDeque::new(),
                });
            }
            Err(e) => {
                drop(handle_guard);
                drop(entries);
                let err = Error::io(
                    "spawn_network_worker",
                    name,
                    e.raw_os_error().unwrap_or(1) as u32,
                );
                log::warn!("{err}");
                send_event(
                    &self.tx,
                    &self.notify_ui,
                    capture_reply.unwrap_or(LoadEvent::Error {
                        pane_id,
                        generation,
                        error: err,
                    }),
                );
            }
        }
    }

    /// Drains all currently ready `LoadEvent`s without blocking (called from the UI thread).
    pub fn try_recv(&self) -> Option<LoadEvent> {
        self.rx.try_recv().ok()
    }

    /// Blocking receive with timeout (useful for tests).
    pub fn recv_timeout(&self, timeout: Duration) -> Option<LoadEvent> {
        self.rx.recv_timeout(timeout).ok()
    }
}

impl Drop for IoPool {
    fn drop(&mut self) {
        // 1. Signal local workers to shut down and cancel all queued and active local jobs.
        let active_local: Vec<CancelToken> = {
            let mut guard = self.queue.jobs.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            for job in guard.pending.drain(..) {
                job.cancel.cancel();
            }
            guard.active_tokens.clone()
        };
        for tok in &active_local {
            tok.cancel();
        }
        self.queue.wake.notify_all();

        let elastic_slots = {
            let mut guard = self
                .elastic_workers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };

        // 2. Drain and cancel all active and pending network jobs as well.
        let mut net_entries = {
            let mut guard = self.net_workers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for entry in &mut net_entries {
            entry.current_cancel.cancel();
            for pending in entry.pending.drain(..) {
                pending.cancel.cancel();
            }
        }

        // 3. Bounded wait for EVERY worker (local AND network) so a stalled server behind either a
        //    UNC path or a drive letter can never hang app shutdown forever.
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;

        for worker in &mut self.workers {
            let (lock, cvar) = &*worker.done;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*finished {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let step = (deadline - now).min(Duration::from_millis(25));
                let (next, _) = cvar
                    .wait_timeout(finished, step)
                    .unwrap_or_else(|e| e.into_inner());
                finished = next;
                if !*finished {
                    for tok in &active_local {
                        let _ = tok.retry_cancel_io();
                    }
                }
            }
            let is_done = *finished;
            drop(finished);
            if let Some(thread) = worker.thread.take() {
                if is_done {
                    let _ = thread.join();
                } else {
                    log::warn!(
                        "detaching local I/O worker still blocked in kernel call during shutdown"
                    );
                    thread.detach_stuck();
                }
            }
        }

        for slot in &elastic_slots {
            let (lock, cvar) = &slot.done;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*finished {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let step = (deadline - now).min(Duration::from_millis(25));
                let (next, _) = cvar
                    .wait_timeout(finished, step)
                    .unwrap_or_else(|e| e.into_inner());
                finished = next;
                if !*finished {
                    for tok in &active_local {
                        let _ = tok.retry_cancel_io();
                    }
                }
            }
            let is_done = *finished;
            drop(finished);
            if let Some(thread) = slot.handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
                if is_done {
                    let _ = thread.join();
                } else {
                    log::warn!(
                        "detaching elastic local I/O worker still blocked in kernel call during shutdown"
                    );
                    thread.detach_stuck();
                }
            }
        }

        for entry in &net_entries {
            let (lock, cvar) = &entry.slot.done;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*finished {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let step = (deadline - now).min(Duration::from_millis(25));
                let (next, _) = cvar
                    .wait_timeout(finished, step)
                    .unwrap_or_else(|e| e.into_inner());
                finished = next;
                if !*finished {
                    let _ = entry.current_cancel.retry_cancel_io();
                }
            }
            let is_done = *finished;
            drop(finished);
            if let Some(thread) = entry
                .slot
                .handle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                if is_done {
                    let _ = thread.join();
                } else {
                    log::warn!(
                        "detaching network I/O worker still blocked in kernel call during shutdown"
                    );
                    thread.detach_stuck();
                }
            }
        }
    }
}

fn worker_loop(
    queue: &SharedQueue,
    tx: &mpsc::Sender<LoadEvent>,
    notify_ui: &WakeCallback,
    hooks: &TestHooks,
) {
    // Open a handle to this worker thread once with `THREAD_TERMINATE` so `CancelToken::cancel`
    // can call `CancelSynchronousIo`. Dropped cleanly when the worker exits.
    let self_thread = match WinHandle::open_current_thread() {
        Ok(h) => Some(Arc::new(h)),
        Err(e) => {
            log::warn!("OpenThread for CancelSynchronousIo failed: {e}");
            None
        }
    };
    let mut buf = vec![0u64; DIR_BUFFER_U64_LEN];

    loop {
        let job = {
            let mut guard = queue.jobs.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(j) = guard.pending.pop_front() {
                    guard.active_tokens.push(j.cancel.clone());
                    break Some(j);
                }
                if guard.shutdown {
                    guard.live_local_workers = guard.live_local_workers.saturating_sub(1);
                    break None;
                }
                guard.idle_local_workers += 1;
                #[cfg(test)]
                queue.idle_cv.notify_all();
                guard = queue.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
                guard.idle_local_workers = guard.idle_local_workers.saturating_sub(1);
            }
        };

        let Some(job) = job else {
            return;
        };

        let tok_ref = job.cancel.clone();
        execute_job(job, self_thread.as_ref(), &mut buf, tx, notify_ui, hooks);

        let mut guard = queue.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard
            .active_tokens
            .iter()
            .position(|t| Arc::ptr_eq(&t.state, &tok_ref.state))
        {
            guard.active_tokens.swap_remove(pos);
        }
    }
}

fn elastic_worker_loop(
    queue: &SharedQueue,
    tx: &mpsc::Sender<LoadEvent>,
    notify_ui: &WakeCallback,
    hooks: &TestHooks,
    idle_timeout: Duration,
) {
    let self_thread = match WinHandle::open_current_thread() {
        Ok(h) => Some(Arc::new(h)),
        Err(e) => {
            log::warn!("OpenThread for elastic I/O worker failed: {e}");
            None
        }
    };
    let mut buf = vec![0u64; DIR_BUFFER_U64_LEN];
    let mut first_acquire = true;

    loop {
        let job = {
            let mut guard = queue.jobs.lock().unwrap_or_else(|e| e.into_inner());
            if first_acquire {
                first_acquire = false;
                guard.starting_local_workers = guard.starting_local_workers.saturating_sub(1);
            }
            let mut waited_idle = false;
            loop {
                if let Some(j) = guard.pending.pop_front() {
                    guard.active_tokens.push(j.cancel.clone());
                    break Some(j);
                }
                if guard.shutdown || waited_idle {
                    guard.live_local_workers = guard.live_local_workers.saturating_sub(1);
                    break None;
                }
                guard.idle_local_workers += 1;
                let (next, res) = queue
                    .wake
                    .wait_timeout(guard, idle_timeout)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
                guard.idle_local_workers = guard.idle_local_workers.saturating_sub(1);
                if res.timed_out() {
                    waited_idle = true;
                }
            }
        };

        let Some(job) = job else {
            return;
        };

        let tok_ref = job.cancel.clone();
        execute_job(job, self_thread.as_ref(), &mut buf, tx, notify_ui, hooks);

        let mut guard = queue.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard
            .active_tokens
            .iter()
            .position(|t| Arc::ptr_eq(&t.state, &tok_ref.state))
        {
            guard.active_tokens.swap_remove(pos);
        }
    }
}

fn send_event(tx: &mpsc::Sender<LoadEvent>, notify_ui: &WakeCallback, event: LoadEvent) {
    if tx.send(event).is_ok() {
        notify_ui();
    }
}

fn open_watch_dir_with_hooks(path: &WidePath, hooks: &TestHooks) -> Result<WinHandle, WinError> {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref watch_hook) = hooks.watch_open_hook
        && let Some(res) = watch_hook(path)
    {
        return res;
    }
    let _ = hooks;
    let ext_cstr = path.extended_cstr().map_err(|_| WinError(87))?;
    open_directory_for_watch(&ext_cstr)
}

/// The opened folder's final path (links resolved, `\\?\X:\...` form) when it is verified to be
/// on a local volume; `None` if remote, unknown, or the check failed.
fn verified_local_dir(dir: &WinHandle, hooks: &TestHooks) -> Option<Vec<u16>> {
    let final_path = final_path_of(dir).ok()?;
    #[cfg(any(test, feature = "test-hooks"))]
    let local = match hooks.local_hook {
        Some(ref hook) => hook(&final_path),
        None => crate::path::final_path_is_local(&final_path),
    };
    #[cfg(not(any(test, feature = "test-hooks")))]
    let local = {
        let _ = hooks;
        crate::path::final_path_is_local(&final_path)
    };
    (local == Some(true)).then_some(final_path)
}

fn open_dir_with_hooks(
    path: &WidePath,
    cancel: &CancelToken,
    hooks: &TestHooks,
) -> Result<WinHandle, WinError> {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref open_hook) = hooks.open_hook
        && let Some(res) = open_hook(path, cancel)
    {
        return res;
    }
    let _ = (cancel, hooks);
    let ext_cstr = path.extended_cstr().map_err(|_| WinError(87))?;
    open_directory_for_listing(&ext_cstr)
}

/// Builds a test `OpenHook` that stalls directory opens to `\\<server_name>\...` in a real
/// blocking Win32 `ReadFile` on an anonymous pipe (interruptible via `CancelSynchronousIo`), or
/// in an uninterruptible wait when `uninterruptible` is true (to exercise bounded shutdown detach).
#[cfg(any(test, feature = "test-hooks"))]
pub fn make_stalled_unc_hook(server_name: &str, uninterruptible: bool) -> OpenHook {
    let target_key: Vec<u16> = server_name.to_ascii_lowercase().encode_utf16().collect();
    Arc::new(move |path, _cancel| {
        if path.network_server_key().as_deref() != Some(target_key.as_slice()) {
            return None;
        }
        if uninterruptible {
            // Uninterruptible kernel/sleep stall to verify bounded shutdown detaches promptly.
            std::thread::sleep(Duration::from_secs(30));
            return Some(Err(WinError(995)));
        }
        // Real Win32 blocking kernel read on an open pipe whose write end is never written to.
        // Only `CancelSynchronousIo` wakes this call (returning `ERROR_OPERATION_ABORTED`).
        match qx_win::handle::create_blocking_pipe() {
            Ok((read_end, _write_end)) => match read_end.read_one_byte() {
                Ok(_) => Some(Err(WinError(995))),
                Err(e) => Some(Err(e)),
            },
            Err(e) => Some(Err(e)),
        }
    })
}

/// The event for a job dropped before it produced a result. A selection capture always answers
/// its own request (identities unknown), so the UI never waits on it.
fn dropped_event(pane_id: usize, generation: u64, kind: &JobKind) -> LoadEvent {
    match kind {
        JobKind::CaptureSelection {
            request_id, names, ..
        } => LoadEvent::SelectionCaptured {
            pane_id,
            request_id: *request_id,
            identities: vec![None; names.len()],
        },
        _ => LoadEvent::Cancelled {
            pane_id,
            generation,
        },
    }
}

fn execute_job(
    job: LoadJob,
    self_thread: Option<&Arc<WinHandle>>,
    buf: &mut [u64],
    tx: &mpsc::Sender<LoadEvent>,
    notify_ui: &WakeCallback,
    hooks: &TestHooks,
) {
    // Register thread handle under lock and re-check cancel flag BEFORE any blocking call.
    let Some(_active_guard) = job.cancel.enter_worker(self_thread) else {
        send_event(
            tx,
            notify_ui,
            dropped_event(job.pane_id, job.generation, &job.kind),
        );
        return;
    };

    if job.cancel.is_cancelled() {
        send_event(
            tx,
            notify_ui,
            dropped_event(job.pane_id, job.generation, &job.kind),
        );
        return;
    }

    let watch_registrar = match job.kind {
        JobKind::DeltaStat { delta_seq, names } => {
            let mut updates = Vec::with_capacity(names.len());
            for name in names {
                if job.cancel.is_cancelled() {
                    return;
                }
                let child = job.path.join_child(&name);
                let Ok(ext) = child.extended_cstr() else {
                    continue;
                };
                match stat_entry_with_name(&ext) {
                    Ok(Some(res)) => updates.push(DeltaUpdate {
                        name: res.exact_name.unwrap_or(name),
                        stat: Some(res.stat),
                    }),
                    Ok(None) => updates.push(DeltaUpdate { name, stat: None }),
                    Err(e) => {
                        log::debug!("delta stat failed for '{}': {e}", child.to_lossy_utf8());
                    }
                }
            }
            #[cfg(any(test, feature = "test-hooks"))]
            if let Some(ref hook) = hooks.delta_stat_hook {
                hook(job.pane_id, job.generation, delta_seq);
            }
            if !job.cancel.is_cancelled() {
                send_event(
                    tx,
                    notify_ui,
                    LoadEvent::Delta {
                        pane_id: job.pane_id,
                        generation: job.generation,
                        delta_seq,
                        updates,
                    },
                );
            }
            return;
        }
        JobKind::CaptureSelection {
            request_id,
            verified_local_dir,
            names,
        } => {
            #[cfg(any(test, feature = "test-hooks"))]
            if let Some(ref hook) = hooks.capture_hook {
                hook(request_id, std::thread::current().id());
            }
            let target_parent = verified_local_dir
                .as_deref()
                .and_then(|d| WidePath::from_utf16(d).ok())
                .unwrap_or_else(|| job.path.clone());
            // Always answer, even when cancelled (unfinished items stay `None`).
            let identities =
                snapshot_items_identities_cancellable(&target_parent, &names, job.cancel.flag());
            send_event(
                tx,
                notify_ui,
                LoadEvent::SelectionCaptured {
                    pane_id: job.pane_id,
                    request_id,
                    identities,
                },
            );
            return;
        }
        JobKind::Enumerate { watch_registrar } => watch_registrar,
    };

    // Arm the change watch BEFORE opening/enumerating the baseline directory so no filesystem
    // change between enumeration start and watch activation can be missed, while keeping
    // potentially slow opens (e.g. a local junction to an offline share) off `qx-watcher`.
    if let Some(reg) = watch_registrar
        && !job.path.is_network()
    {
        match open_watch_dir_with_hooks(&job.path, hooks) {
            Ok(watch_handle) => {
                if job.cancel.is_cancelled() {
                    send_event(
                        tx,
                        notify_ui,
                        LoadEvent::Cancelled {
                            pane_id: job.pane_id,
                            generation: job.generation,
                        },
                    );
                    return;
                }
                if let Some(watch) =
                    reg.attach_opened_handle(job.pane_id, job.generation, watch_handle)
                {
                    if job.cancel.is_cancelled() {
                        drop(watch);
                        send_event(
                            tx,
                            notify_ui,
                            LoadEvent::Cancelled {
                                pane_id: job.pane_id,
                                generation: job.generation,
                            },
                        );
                        return;
                    }
                    send_event(
                        tx,
                        notify_ui,
                        LoadEvent::WatchArmed {
                            pane_id: job.pane_id,
                            generation: job.generation,
                            watch,
                        },
                    );
                }
            }
            Err(_) if job.cancel.is_cancelled() => {
                send_event(
                    tx,
                    notify_ui,
                    LoadEvent::Cancelled {
                        pane_id: job.pane_id,
                        generation: job.generation,
                    },
                );
                return;
            }
            Err(e) => {
                log::debug!(
                    "pre-enum watch open failed for '{}': {e}",
                    job.path.to_lossy_utf8()
                );
            }
        }
    }

    let dir_handle = match open_dir_with_hooks(&job.path, &job.cancel, hooks) {
        Ok(h) => h,
        Err(e) => {
            if job.cancel.is_cancelled() {
                send_event(
                    tx,
                    notify_ui,
                    LoadEvent::Cancelled {
                        pane_id: job.pane_id,
                        generation: job.generation,
                    },
                );
            } else {
                let err = Error::io("open_directory", job.path.to_lossy_utf8(), e.code());
                log::warn!("{err}");
                send_event(
                    tx,
                    notify_ui,
                    LoadEvent::Error {
                        pane_id: job.pane_id,
                        generation: job.generation,
                        error: err,
                    },
                );
            }
            return;
        }
    };

    // Re-check right after the blocking open returned before starting directory enumeration.
    if job.cancel.is_cancelled() {
        send_event(
            tx,
            notify_ui,
            LoadEvent::Cancelled {
                pane_id: job.pane_id,
                generation: job.generation,
            },
        );
        return;
    }

    let mut chunk = Listing::new();
    // Rides on the first chunk to reach the UI (later chunks only extend it).
    chunk.local_dir = verified_local_dir(&dir_handle, hooks);
    let mut total_entries = 0usize;
    let mut streamed = false;
    let start = Instant::now();
    let mut last_flush = start;

    let enum_res =
        enumerate_directory_batches(&dir_handle, buf, job.cancel.flag(), |ev| match ev {
            DirBatchEvent::Entry {
                name,
                size,
                mtime,
                attrs,
            } => {
                chunk.push(name, size, mtime, attrs);
                total_entries += 1;
            }
            DirBatchEvent::BatchEnd => {
                #[cfg(any(test, feature = "test-hooks"))]
                if let Some(ref hook) = hooks.batch_hook {
                    hook(job.pane_id, job.generation);
                }
                if job.cancel.is_cancelled() {
                    return;
                }
                let now = Instant::now();
                let should_flush = if !streamed {
                    total_entries >= STREAMING_THRESHOLD_ENTRIES
                        || (!chunk.is_empty() && now.duration_since(start) >= BATCH_INTERVAL)
                } else {
                    !chunk.is_empty() && now.duration_since(last_flush) >= BATCH_INTERVAL
                };
                if should_flush {
                    let is_first = !streamed;
                    streamed = true;
                    last_flush = now;
                    let batch = std::mem::take(&mut chunk);
                    send_event(
                        tx,
                        notify_ui,
                        LoadEvent::Batch {
                            pane_id: job.pane_id,
                            generation: job.generation,
                            chunk: batch,
                            is_first,
                        },
                    );
                }
            }
        });

    match enum_res {
        Ok(EnumStatus::Cancelled) => {
            send_event(
                tx,
                notify_ui,
                LoadEvent::Cancelled {
                    pane_id: job.pane_id,
                    generation: job.generation,
                },
            );
        }
        Ok(EnumStatus::Completed) => {
            if job.cancel.is_cancelled() {
                send_event(
                    tx,
                    notify_ui,
                    LoadEvent::Cancelled {
                        pane_id: job.pane_id,
                        generation: job.generation,
                    },
                );
            } else {
                if !streamed {
                    chunk.shrink_to_fit();
                }
                send_event(
                    tx,
                    notify_ui,
                    LoadEvent::Complete {
                        pane_id: job.pane_id,
                        generation: job.generation,
                        chunk,
                        was_streamed: streamed,
                    },
                );
            }
        }
        Err(e) => {
            if job.cancel.is_cancelled() {
                send_event(
                    tx,
                    notify_ui,
                    LoadEvent::Cancelled {
                        pane_id: job.pane_id,
                        generation: job.generation,
                    },
                );
            } else {
                let err = Error::io("list_directory", job.path.to_lossy_utf8(), e.code());
                log::warn!("{err}");
                send_event(
                    tx,
                    notify_ui,
                    LoadEvent::Error {
                        pane_id: job.pane_id,
                        generation: job.generation,
                        error: err,
                    },
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Barrier;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    /// Uses the crate-wide `TEST_COUNTER_LOCK` so `io_pool` and `watcher` counter tests never race.
    fn lock_counters() -> std::sync::MutexGuard<'static, ()> {
        crate::TEST_COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    impl TempDir {
        fn create(prefix: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn pool_with_hooks(workers: usize, hooks: TestHooks) -> IoPool {
        let max_w = workers.max(1);
        IoPool::build(
            1,
            max_w,
            ELASTIC_LOCAL_IDLE_TIMEOUT,
            Arc::new(|| {}),
            hooks,
            OwnedThread::spawn,
        )
        .unwrap()
    }

    fn wait_counters_return_to(expected: qx_win::LiveCounters, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let now = qx_win::LiveCounters::snapshot();
            if now.threads == expected.threads && now.handles() == expected.handles() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let now = qx_win::LiveCounters::snapshot();
        assert_eq!(
            now.threads, expected.threads,
            "thread counter did not return to baseline"
        );
        assert_eq!(
            now.handles(),
            expected.handles(),
            "handle counter did not return to baseline"
        );
    }

    #[test]
    fn cancelling_big_folder_load_stops_old_job_and_completes_new_folder() {
        let _lock = lock_counters();
        let before = qx_win::LiveCounters::snapshot();

        let big_dir = TempDir::create("qx-cancel-big");
        for i in 0..2_500usize {
            let name = format!("synthetic_large_folder_entry_{i:05}_보고서.txt");
            let _ = std::fs::File::create_new(big_dir.0.join(name)).unwrap();
        }
        let small_dir = TempDir::create("qx-cancel-small");
        for i in 0..10usize {
            let _ = std::fs::File::create_new(small_dir.0.join(format!("small_{i}.txt"))).unwrap();
        }

        let batch1_entered = Arc::new(Barrier::new(2));
        let allow_resume = Arc::new(Barrier::new(2));
        let hook_entered = Arc::clone(&batch1_entered);
        let hook_resume = Arc::clone(&allow_resume);
        let paused_once = Arc::new(AtomicBool::new(false));
        let batch_hook: BatchHook = Arc::new(move |_pane_id, generation| {
            if generation == 1 && !paused_once.swap(true, Ordering::AcqRel) {
                hook_entered.wait();
                hook_resume.wait();
            }
        });

        {
            let pool = pool_with_hooks(
                2,
                TestHooks {
                    batch_hook: Some(batch_hook),
                    open_hook: None,
                    ..TestHooks::default()
                },
            );
            let big_path = WidePath::from_os_str(big_dir.0.as_os_str()).unwrap();
            let small_path = WidePath::from_os_str(small_dir.0.as_os_str()).unwrap();

            let token1 = pool.submit(0, 1, big_path);
            batch1_entered.wait();

            token1.cancel();
            let _token2 = pool.submit(0, 2, small_path);
            allow_resume.wait();

            let mut saw_gen1_cancelled = false;
            let mut saw_gen1_complete = false;
            let mut saw_gen2_complete_count = None;

            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if let Some(ev) = pool.recv_timeout(Duration::from_millis(200)) {
                    match ev {
                        LoadEvent::Cancelled { generation: 1, .. } => saw_gen1_cancelled = true,
                        LoadEvent::Complete { generation: 1, .. } => saw_gen1_complete = true,
                        LoadEvent::Complete {
                            generation: 2,
                            chunk,
                            ..
                        } => {
                            saw_gen2_complete_count = Some(chunk.len());
                        }
                        _ => {}
                    }
                    if saw_gen1_cancelled && saw_gen2_complete_count.is_some() {
                        break;
                    }
                }
            }

            assert!(saw_gen1_cancelled, "old big-folder load must be cancelled");
            assert!(
                !saw_gen1_complete,
                "cancelled load must never emit Complete"
            );
            assert_eq!(saw_gen2_complete_count, Some(10));
        }

        wait_counters_return_to(before, Duration::from_secs(2));
    }

    /// Reproduces the pre-syscall cancellation race AND delayed resumption past multiple retry
    /// backoff cycles WITHOUT any retry loop or flag polling in the test:
    /// 1. 4 distinct slow UNC workers pause right AFTER the pre-open flag check and RIGHT BEFORE
    ///    entering real blocking Win32 `ReadFile` calls on open pipes.
    /// 2. The test calls `token.cancel()` ONCE on each, then waits until every cancel-retry helper
    ///    has already cycled past multiple backoff attempts (>= 6 retries, > 60 ms) BEFORE letting
    ///    the workers enter `ReadFile` (proving the helper never gives up while registered!).
    /// 3. Workers enter `ReadFile` (server never answers; pool stays open; no second cancel).
    /// 4. All 4 reads are still cancelled promptly, all 4 slots are freed, and a 5th distinct
    ///    healthy server succeeds immediately.
    #[test]
    fn cancel_right_before_blocking_kernel_io_stays_armed_and_frees_network_slots() {
        let _lock = lock_counters();
        let before = qx_win::LiveCounters::snapshot();

        let healthy_dir = TempDir::create("qx-healthy-unc-target");
        for i in 0..5usize {
            let _ = std::fs::File::create_new(healthy_dir.0.join(format!("ok_{i}.txt"))).unwrap();
        }
        let healthy_local_path = WidePath::from_os_str(healthy_dir.0.as_os_str()).unwrap();
        let slow_servers: Vec<WidePath> = (0..MAX_NETWORK_WORKERS)
            .map(|i| WidePath::from_str_path(&format!("\\\\slow-race-server-{i}\\share")).unwrap())
            .collect();
        let healthy_unc = WidePath::from_str_path("\\\\healthy-server\\share").unwrap();

        // Keep 4 real blocking pipes alive for the entire test (server never answers!).
        let mut pipes_write = Vec::new();
        let pipes_read: Arc<Mutex<Vec<WinHandle>>> = Arc::new(Mutex::new(Vec::new()));
        for _ in 0..MAX_NETWORK_WORKERS {
            let (r, w) = qx_win::handle::create_blocking_pipe().unwrap();
            pipes_read.lock().unwrap().push(r);
            pipes_write.push(w);
        }

        let ready_to_block = Arc::new(Barrier::new(MAX_NETWORK_WORKERS + 1));
        let enter_kernel_io = Arc::new(Barrier::new(MAX_NETWORK_WORKERS + 1));
        let ready_hook = Arc::clone(&ready_to_block);
        let enter_hook = Arc::clone(&enter_kernel_io);
        let reads_hook = Arc::clone(&pipes_read);
        let healthy_real_path = healthy_local_path.clone();
        let healthy_unc_match = healthy_unc.clone();

        let open_hook: OpenHook = Arc::new(move |path, _cancel| {
            if *path == healthy_unc_match {
                let cstr = healthy_real_path.extended_cstr().unwrap();
                return Some(open_directory_for_listing(&cstr));
            }
            let read_end = reads_hook.lock().unwrap().pop().unwrap();
            // Signal test: we are right before the blocking syscall (NO cancel polling here!).
            ready_hook.wait();
            // Wait until test calls `cancel()` ONCE AND delays past multiple retry cycles!
            enter_hook.wait();
            // Enter a REAL blocking Win32 kernel read. Only `CancelSynchronousIo` can wake it!
            let err = read_end
                .read_one_byte()
                .expect_err("pipe write end is never written to");
            Some(Err(err))
        });

        {
            let pool = pool_with_hooks(
                1,
                TestHooks {
                    batch_hook: None,
                    open_hook: Some(open_hook),
                    max_retry_backoff: Duration::from_millis(8),
                    ..TestHooks::default()
                },
            );

            // Fill all 4 distinct network slots.
            let mut tokens = Vec::new();
            for (i, path) in slow_servers.iter().enumerate() {
                tokens.push(pool.submit(i, (i + 1) as u64, path.clone()));
            }

            // Wait until all 4 workers are right before entering `ReadFile`.
            ready_to_block.wait();

            // Cancel all 4 ONCE right BEFORE they enter `ReadFile` (no retry loop in the test!).
            for tok in &tokens {
                tok.cancel();
            }

            // Deliberately delay entering `ReadFile` until every helper has already cycled past
            // >= 6 backoff retries (simulating a worker resuming after a short deadline expired).
            let retry_wait_deadline = Instant::now() + Duration::from_secs(2);
            while tokens.iter().any(|t| t.retry_attempts() < 6)
                && Instant::now() < retry_wait_deadline
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                tokens.iter().all(|t| t.retry_attempts() >= 6),
                "cancel-retry helpers did not stay active during pre-syscall delay"
            );

            // Now let all 4 workers enter their REAL blocking `ReadFile` calls — with NO second
            // cancel call and NO pool shutdown!
            enter_kernel_io.wait();

            let mut cancelled_count = 0usize;
            let deadline = Instant::now() + Duration::from_secs(5);
            while cancelled_count < MAX_NETWORK_WORKERS && Instant::now() < deadline {
                if let Some(ev) = pool.recv_timeout(Duration::from_millis(200)) {
                    match ev {
                        LoadEvent::Cancelled { generation, .. }
                            if (1..=MAX_NETWORK_WORKERS as u64).contains(&generation) =>
                        {
                            cancelled_count += 1;
                        }
                        other => panic!("unexpected event while awaiting cancels: {other:?}"),
                    }
                }
            }

            // Wait briefly for self-reaping slots to clear, then submit a 5th distinct healthy server.
            let slot_deadline = Instant::now() + Duration::from_secs(2);
            while !pool.net_workers.lock().unwrap().is_empty() && Instant::now() < slot_deadline {
                std::thread::sleep(Duration::from_millis(5));
            }

            let _healthy_tok = pool.submit(99, 100, healthy_unc);
            let healthy_ev = pool.recv_timeout(Duration::from_secs(3)).unwrap();

            // Close pipe write ends AFTER verifying cancellation (so pipes never woke the reads!).
            drop(pipes_write);

            assert_eq!(
                cancelled_count, MAX_NETWORK_WORKERS,
                "all 4 delayed pre-syscall cancelled jobs must abort promptly without a second cancel"
            );
            match healthy_ev {
                LoadEvent::Complete {
                    pane_id: 99,
                    generation: 100,
                    chunk,
                    ..
                } => assert_eq!(chunk.len(), 5),
                other => panic!("expected healthy UNC Complete after slots freed, got {other:?}"),
            }
        }

        wait_counters_return_to(before, Duration::from_secs(2));
    }

    /// Verifies per-server admission (§2.2):
    /// - Repeatedly submitting and cancelling on ONE unresponsive server (`\\stalled-server\...`,
    ///   including mixed case and different shares) occupies at most 1 of the 4 network slots.
    /// - A load from a DIFFERENT healthy server succeeds immediately while the stalled server is
    ///   still stuck.
    /// - 4 distinct stalled servers reach the 4-worker cap and a 5th distinct server fails fast.
    #[test]
    fn repeated_cancels_on_one_stalled_server_never_block_other_healthy_server() {
        let _lock = lock_counters();

        let healthy_dir = TempDir::create("qx-per-server-healthy");
        for i in 0..7usize {
            let _ = std::fs::File::create_new(healthy_dir.0.join(format!("h_{i}.txt"))).unwrap();
        }
        let healthy_real = WidePath::from_os_str(healthy_dir.0.as_os_str()).unwrap();
        let stalled_a = WidePath::from_str_path("\\\\stalled-server\\share1").unwrap();
        let stalled_a_other = WidePath::from_str_path("\\\\STALLED-SERVER\\share2\\sub").unwrap();
        let healthy_b = WidePath::from_str_path("\\\\healthy-server-b\\share").unwrap();

        let release_stalled = Arc::new((Mutex::new(false), Condvar::new()));
        let release_hook = Arc::clone(&release_stalled);
        let stalled_entered = Arc::new(AtomicUsize::new(0));
        let stalled_entered_hook = Arc::clone(&stalled_entered);
        let healthy_b_key = healthy_b.network_server_key().unwrap();
        let healthy_real_hook = healthy_real.clone();

        let open_hook: OpenHook = Arc::new(move |path, _cancel| {
            if path.network_server_key().as_deref() == Some(healthy_b_key.as_slice()) {
                let cstr = healthy_real_hook.extended_cstr().unwrap();
                return Some(open_directory_for_listing(&cstr));
            }
            stalled_entered_hook.fetch_add(1, Ordering::AcqRel);
            let (lock, cvar) = &*release_hook;
            let mut done = lock.lock().unwrap();
            while !*done {
                done = cvar.wait(done).unwrap();
            }
            Some(Err(WinError(995)))
        });

        let pool = pool_with_hooks(
            1,
            TestHooks {
                batch_hook: None,
                open_hook: Some(open_hook),
                ..TestHooks::default()
            },
        );

        // 1. Stall one worker on `stalled-server`, then repeatedly cancel and refresh it 10 times
        //    across both shares/cases on that same server.
        let tok0 = pool.submit(0, 1, stalled_a.clone());
        let deadline = Instant::now() + Duration::from_secs(3);
        while stalled_entered.load(Ordering::Acquire) < 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(stalled_entered.load(Ordering::Acquire), 1);
        tok0.cancel();

        for i in 2..=11u64 {
            let p = if i % 2 == 0 {
                stalled_a.clone()
            } else {
                stalled_a_other.clone()
            };
            let tok = pool.submit(0, i, p);
            tok.cancel();
        }

        // At most ONE worker slot may be occupied by `stalled-server`!
        assert_eq!(
            pool.net_workers.lock().unwrap().len(),
            1,
            "repeated refreshes on one stalled server must consume at most 1 network slot"
        );

        // 2. A different healthy server gets a worker and succeeds immediately!
        let _healthy_tok = pool.submit(1, 50, healthy_b);
        let mut healthy_count = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some(LoadEvent::Complete {
                pane_id: 1,
                generation: 50,
                chunk,
                ..
            }) = pool.recv_timeout(Duration::from_millis(200))
            {
                healthy_count = Some(chunk.len());
                break;
            }
        }
        assert_eq!(
            healthy_count,
            Some(7),
            "healthy server must succeed while another server is stalled"
        );

        // Wait for healthy server's self-reaping worker to exit back down to 1 stalled slot.
        let reap_deadline = Instant::now() + Duration::from_secs(2);
        while pool.net_workers.lock().unwrap().len() > 1 && Instant::now() < reap_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }

        // 3. Verify 4 distinct stalled servers fill the 4-worker cap and a 5th fails fast.
        for s in 1..MAX_NETWORK_WORKERS {
            let p = WidePath::from_str_path(&format!("\\\\stalled-extra-{s}\\share")).unwrap();
            let _ = pool.submit(s, 100 + s as u64, p);
        }
        let fill_deadline = Instant::now() + Duration::from_secs(3);
        while stalled_entered.load(Ordering::Acquire) < MAX_NETWORK_WORKERS
            && Instant::now() < fill_deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(pool.net_workers.lock().unwrap().len(), MAX_NETWORK_WORKERS);

        let fifth = WidePath::from_str_path("\\\\fifth-server\\share").unwrap();
        let _ = pool.submit(9, 200, fifth);
        let mut saw_cap_error = false;
        let err_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < err_deadline {
            if let Some(LoadEvent::Error {
                pane_id: 9,
                generation: 200,
                error: Error::Io { code, .. },
            }) = pool.recv_timeout(Duration::from_millis(200))
            {
                assert_eq!(code, ERROR_SEM_TIMEOUT);
                saw_cap_error = true;
                break;
            }
        }
        assert!(
            saw_cap_error,
            "5th distinct server must fail fast once 4 stalled servers fill the cap"
        );

        // Release simulated stalled threads before dropping the pool cleanly.
        let (lock, cvar) = &*release_stalled;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
        drop(pool);
    }

    /// Regression test: holding pane A on a server while panes B and C submit folders on that same
    /// server must keep a single worker for the server, serve A, B, and C in order without C
    /// dropping B's request, and only replace a pending request when superseded by the SAME pane.
    #[test]
    fn multiple_panes_on_same_server_all_receive_their_own_listings() {
        let _lock = lock_counters();
        let before = qx_win::LiveCounters::snapshot();

        let dir_a = TempDir::create("qx-same-srv-a");
        for i in 0..3usize {
            let _ = std::fs::File::create_new(dir_a.0.join(format!("a_{i}.txt"))).unwrap();
        }
        let dir_b = TempDir::create("qx-same-srv-b");
        for i in 0..5usize {
            let _ = std::fs::File::create_new(dir_b.0.join(format!("b_{i}.txt"))).unwrap();
        }
        let dir_c = TempDir::create("qx-same-srv-c");
        for i in 0..7usize {
            let _ = std::fs::File::create_new(dir_c.0.join(format!("c_{i}.txt"))).unwrap();
        }

        let real_a = WidePath::from_os_str(dir_a.0.as_os_str()).unwrap();
        let real_b = WidePath::from_os_str(dir_b.0.as_os_str()).unwrap();
        let real_c = WidePath::from_os_str(dir_c.0.as_os_str()).unwrap();

        let unc_a = WidePath::from_str_path("\\\\shared-server\\a").unwrap();
        let unc_b_old = WidePath::from_str_path("\\\\shared-server\\b_old").unwrap();
        let unc_b = WidePath::from_str_path("\\\\shared-server\\b").unwrap();
        let unc_c = WidePath::from_str_path("\\\\shared-server\\c").unwrap();

        let a_entered = Arc::new(Barrier::new(2));
        let release_a = Arc::new(Barrier::new(2));
        let a_entered_hook = Arc::clone(&a_entered);
        let release_a_hook = Arc::clone(&release_a);
        let unc_a_m = unc_a.clone();
        let unc_b_m = unc_b.clone();
        let unc_c_m = unc_c.clone();

        let open_hook: OpenHook = Arc::new(move |path, _cancel| {
            if *path == unc_a_m {
                a_entered_hook.wait();
                release_a_hook.wait();
                let cstr = real_a.extended_cstr().unwrap();
                return Some(open_directory_for_listing(&cstr));
            }
            if *path == unc_b_m {
                let cstr = real_b.extended_cstr().unwrap();
                return Some(open_directory_for_listing(&cstr));
            }
            if *path == unc_c_m {
                let cstr = real_c.extended_cstr().unwrap();
                return Some(open_directory_for_listing(&cstr));
            }
            panic!("unexpected path opened: {}", path.to_lossy_utf8());
        });

        {
            let pool = pool_with_hooks(
                1,
                TestHooks {
                    batch_hook: None,
                    open_hook: Some(open_hook),
                    ..TestHooks::default()
                },
            );

            // Start pane A (pane_id=1) on `shared-server` and hold it inside open_hook.
            let _tok_a = pool.submit(1, 10, unc_a);
            a_entered.wait();

            // While A is running, submit pane B (gen 20), supersede pane B with gen 21, and
            // submit pane C (gen 30) on the exact same server.
            let _tok_b_old = pool.submit(2, 20, unc_b_old);
            let _tok_b = pool.submit(2, 21, unc_b);
            let _tok_c = pool.submit(3, 30, unc_c);

            // Still at most ONE worker for `shared-server`, holding B(21) and C(30) pending.
            {
                let list = pool.net_workers.lock().unwrap();
                assert_eq!(list.len(), 1);
                assert_eq!(list[0].pending.len(), 2);
            }

            // Release A so the single server worker serves A, B(21), and C(30) in order.
            release_a.wait();

            let mut results = Vec::new();
            let mut b_old_cancelled = false;
            let deadline = Instant::now() + Duration::from_secs(5);
            while results.len() < 3 && Instant::now() < deadline {
                if let Some(ev) = pool.recv_timeout(Duration::from_millis(200)) {
                    match ev {
                        LoadEvent::Cancelled {
                            pane_id: 2,
                            generation: 20,
                        } => b_old_cancelled = true,
                        LoadEvent::Complete {
                            pane_id,
                            generation,
                            chunk,
                            ..
                        } => results.push((pane_id, generation, chunk.len())),
                        other => panic!("unexpected event: {other:?}"),
                    }
                }
            }

            assert!(
                b_old_cancelled,
                "superseded same-pane request B(20) must be cancelled"
            );
            assert_eq!(
                results,
                vec![(1, 10, 3), (2, 21, 5), (3, 30, 7)],
                "all three panes must receive listings for their own current requests in order"
            );
        }

        wait_counters_return_to(before, Duration::from_secs(2));
    }

    /// Verifies finished UNC worker threads are reaped immediately on completion: after several
    /// UNC loads complete and the user switches to local folders (with the pool STILL ALIVE and
    /// NO further network requests), both debug counters and real OS handle counts return to
    /// baseline.
    #[test]
    fn completed_unc_workers_reap_immediately_while_pool_stays_alive() {
        let _lock = lock_counters();

        let dir = TempDir::create("qx-unc-reap");
        for i in 0..12usize {
            let _ = std::fs::File::create_new(dir.0.join(format!("item_{i:02}.txt"))).unwrap();
        }
        let local_path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();
        let unc_path = WidePath::from_str_path("\\\\fast-unc-server\\share").unwrap();

        let real_path_for_hook = local_path.clone();
        let open_hook: OpenHook = Arc::new(move |path, _cancel| {
            if path.is_unc() {
                let cstr = real_path_for_hook.extended_cstr().unwrap();
                return Some(open_directory_for_listing(&cstr));
            }
            None
        });

        let pool = pool_with_hooks(
            2,
            TestHooks {
                batch_hook: None,
                open_hook: Some(open_hook),
                ..TestHooks::default()
            },
        );

        // Warm up the 2 fixed local workers so their thread handles and OS threadpool settle.
        for g in 1..=4u64 {
            let _ = pool.submit(0, g, local_path.clone());
            let ev = pool.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(matches!(ev, LoadEvent::Complete { .. }));
        }

        let baseline_counters = qx_win::LiveCounters::snapshot();
        let baseline_os_handles = qx_win::metrics::current_process_handle_count().unwrap();

        // Run 8 UNC loads to completion.
        for g in 10..18u64 {
            let _ = pool.submit(1, g, unc_path.clone());
            let ev = pool.recv_timeout(Duration::from_secs(3)).unwrap();
            match ev {
                LoadEvent::Complete { chunk, .. } => assert_eq!(chunk.len(), 12),
                other => panic!("expected Complete for UNC load, got {other:?}"),
            }
        }

        // Switch to local folders only, with NO further network requests and `pool` STILL ALIVE.
        for g in 20..24u64 {
            let _ = pool.submit(0, g, local_path.clone());
            let ev = pool.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(matches!(ev, LoadEvent::Complete { .. }));
        }

        // With the pool still alive, wait briefly for exiting UNC threads to finish OS teardown,
        // then assert BOTH debug counters and real OS handle counts are back at baseline.
        wait_counters_return_to(baseline_counters, Duration::from_secs(2));
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut cur_handles = qx_win::metrics::current_process_handle_count().unwrap();
        while cur_handles > baseline_os_handles && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            cur_handles = qx_win::metrics::current_process_handle_count().unwrap();
        }
        assert!(
            cur_handles <= baseline_os_handles,
            "OS handle count did not return to baseline while pool stayed alive: baseline={baseline_os_handles}, now={cur_handles}"
        );
        assert!(
            pool.net_workers.lock().unwrap().is_empty(),
            "finished UNC slots must be removed immediately"
        );
    }

    #[test]
    fn cancel_before_open_does_not_affect_next_job_and_stalled_unc_never_blocks_local_load() {
        let _lock = lock_counters();
        let before = qx_win::LiveCounters::snapshot();

        let local_dir = TempDir::create("qx-local-fast");
        for i in 0..8usize {
            let _ = std::fs::File::create_new(local_dir.0.join(format!("local_{i}.txt"))).unwrap();
        }
        let local_path = WidePath::from_os_str(local_dir.0.as_os_str()).unwrap();
        let unc_a = WidePath::from_str_path("\\\\slow-server-a\\share").unwrap();
        let unc_b = WidePath::from_str_path("\\\\slow-server-b\\share").unwrap();

        let unc_entered = Arc::new(AtomicUsize::new(0));
        let unc_entered_hook = Arc::clone(&unc_entered);
        let local_open_calls = Arc::new(AtomicUsize::new(0));
        let local_open_calls_hook = Arc::clone(&local_open_calls);
        let (r1, w1) = qx_win::handle::create_blocking_pipe().unwrap();
        let (r2, w2) = qx_win::handle::create_blocking_pipe().unwrap();
        let pipes = Arc::new(Mutex::new(vec![r1, r2]));
        let pipes_hook = Arc::clone(&pipes);

        let open_hook: OpenHook = Arc::new(move |path, _cancel| {
            if path.is_unc() {
                unc_entered_hook.fetch_add(1, Ordering::AcqRel);
                let r = pipes_hook.lock().unwrap().pop().unwrap();
                let err = r.read_one_byte().expect_err("blocking pipe read");
                return Some(Err(err));
            }
            local_open_calls_hook.fetch_add(1, Ordering::AcqRel);
            None
        });

        {
            let pool = pool_with_hooks(
                1,
                TestHooks {
                    batch_hook: None,
                    open_hook: Some(open_hook),
                    ..TestHooks::default()
                },
            );

            let tok_unc_a = pool.submit(1, 10, unc_a);
            let tok_unc_b = pool.submit(2, 11, unc_b);

            let wait_start = Instant::now();
            while unc_entered.load(Ordering::Acquire) < 2
                && wait_start.elapsed() < Duration::from_secs(3)
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(unc_entered.load(Ordering::Acquire), 2);

            // While BOTH UNC loads are blocked in kernel reads, local load completes immediately.
            let t0 = Instant::now();
            let _tok_local = pool.submit(0, 1, local_path.clone());
            let ev = pool.recv_timeout(Duration::from_secs(2)).unwrap();
            match ev {
                LoadEvent::Complete {
                    pane_id: 0,
                    generation: 1,
                    chunk,
                    ..
                } => assert_eq!(chunk.len(), 8),
                other => panic!("expected fast local Complete while UNC stalled, got {other:?}"),
            }
            assert!(t0.elapsed() < Duration::from_secs(1));

            // Pre-cancelled local job skips open and does not affect the next job on the same worker.
            let count_before_precancel = local_open_calls.load(Ordering::Acquire);
            {
                let mut q = pool.queue.jobs.lock().unwrap();
                let precancelled = CancelToken::new();
                precancelled.cancel();
                q.pending.push_back(LoadJob {
                    pane_id: 0,
                    generation: 2,
                    path: local_path.clone(),
                    kind: JobKind::Enumerate {
                        watch_registrar: None,
                    },
                    cancel: precancelled,
                });
                pool.queue.wake.notify_one();
            }
            let ev_pre = pool.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(
                ev_pre,
                LoadEvent::Cancelled {
                    pane_id: 0,
                    generation: 2
                }
            ));
            assert_eq!(
                local_open_calls.load(Ordering::Acquire),
                count_before_precancel
            );

            let _tok_next = pool.submit(0, 3, local_path);
            let ev_next = pool.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(
                ev_next,
                LoadEvent::Complete {
                    pane_id: 0,
                    generation: 3,
                    ..
                }
            ));

            // Cancel both blocking UNC loads; verify both abort via CancelSynchronousIo.
            tok_unc_a.cancel();
            tok_unc_b.cancel();
            let mut unc_cancelled = 0usize;
            let deadline = Instant::now() + Duration::from_secs(3);
            while unc_cancelled < 2 && Instant::now() < deadline {
                if let Some(LoadEvent::Cancelled {
                    generation: 10 | 11,
                    ..
                }) = pool.recv_timeout(Duration::from_millis(200))
                {
                    unc_cancelled += 1;
                }
            }
            drop(w1);
            drop(w2);
            assert_eq!(unc_cancelled, 2);
        }

        wait_counters_return_to(before, Duration::from_secs(2));
    }

    #[test]
    fn shutdown_does_not_hang_on_uninterruptible_drive_letter_or_unc_worker() {
        let _lock = lock_counters();
        let drive_path = WidePath::from_str_path("C:\\").unwrap();
        let unc_path = WidePath::from_str_path("\\\\dead-server\\share").unwrap();
        let entered = Arc::new(AtomicUsize::new(0));
        let entered_hook = Arc::clone(&entered);
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let release_hook = Arc::clone(&release);

        let open_hook: OpenHook = Arc::new(move |_path, _cancel| {
            entered_hook.fetch_add(1, Ordering::AcqRel);
            // Simulate an uninterruptible stalled open (e.g. hung drive letter or dead SMB server).
            let (lock, cvar) = &*release_hook;
            let mut done = lock.lock().unwrap();
            while !*done {
                done = cvar.wait(done).unwrap();
            }
            Some(Err(WinError(995)))
        });

        let pool = pool_with_hooks(
            1,
            TestHooks {
                batch_hook: None,
                open_hook: Some(open_hook),
                ..TestHooks::default()
            },
        );
        let _tok_drive = pool.submit(0, 1, drive_path);
        let _tok_unc = pool.submit(1, 2, unc_path);
        let wait_start = Instant::now();
        while entered.load(Ordering::Acquire) < 2 && wait_start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(entered.load(Ordering::Acquire), 2);

        let t0 = Instant::now();
        let watchdog = qx_win::test_watchdog::Watchdog::arm(
            "IoPool::drop with stalled workers",
            Duration::from_secs(5),
        );
        drop(pool);
        watchdog.disarm();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "IoPool::drop hung waiting on stalled drive-letter/UNC workers ({:?})",
            t0.elapsed()
        );

        // Release simulated stuck threads so they exit cleanly before test teardown.
        let (lock, cvar) = &*release;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
        std::thread::sleep(Duration::from_millis(30));
    }

    #[test]
    fn spawn_failure_shuts_down_started_workers_and_restores_counters() {
        let _lock = lock_counters();
        let before = qx_win::LiveCounters::snapshot();

        let spawned = AtomicUsize::new(0);
        let t0 = Instant::now();
        let watchdog = qx_win::test_watchdog::Watchdog::arm(
            "IoPool::build after spawn failure",
            Duration::from_secs(5),
        );
        let res = IoPool::build(
            2,
            2,
            ELASTIC_LOCAL_IDLE_TIMEOUT,
            Arc::new(|| {}),
            TestHooks::default(),
            |name, f| {
                let idx = spawned.fetch_add(1, Ordering::AcqRel);
                if idx == 1 {
                    Err(io::Error::from_raw_os_error(8)) // ERROR_NOT_ENOUGH_MEMORY
                } else {
                    OwnedThread::spawn(name, f)
                }
            },
        );

        watchdog.disarm();
        assert!(res.is_err(), "second worker spawn failure must return Err");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "constructor hung instead of waking started worker on spawn failure"
        );

        wait_counters_return_to(before, Duration::from_secs(2));
    }

    #[test]
    fn elastic_local_worker_runs_concurrent_jobs_and_reaps_to_one_idle_worker() {
        let _lock = lock_counters();
        let before = qx_win::LiveCounters::snapshot();
        let dir_a = TempDir::create("qx-elastic-a");
        let dir_b = TempDir::create("qx-elastic-b");
        for i in 0..4usize {
            let _ = std::fs::File::create_new(dir_a.0.join(format!("a_{i}.txt"))).unwrap();
            let _ = std::fs::File::create_new(dir_b.0.join(format!("b_{i}.txt"))).unwrap();
        }
        let path_a = WidePath::from_os_str(dir_a.0.as_os_str()).unwrap();
        let path_b = WidePath::from_os_str(dir_b.0.as_os_str()).unwrap();

        let a_entered = Arc::new(Barrier::new(2));
        let release_a = Arc::new(Barrier::new(2));
        let a_entered_h = Arc::clone(&a_entered);
        let release_a_h = Arc::clone(&release_a);
        let path_a_m = path_a.clone();

        let open_hook: OpenHook = Arc::new(move |p, _| {
            if *p == path_a_m {
                a_entered_h.wait();
                release_a_h.wait();
            }
            None
        });

        {
            let pool = IoPool::build(
                1,
                2,
                Duration::from_millis(80),
                Arc::new(|| {}),
                TestHooks {
                    open_hook: Some(open_hook),
                    ..TestHooks::default()
                },
                OwnedThread::spawn,
            )
            .unwrap();

            // At rest, only 1 permanent local worker exists.
            assert_eq!(pool.queue.jobs.lock().unwrap().live_local_workers, 1);
            #[cfg(debug_assertions)]
            assert_eq!(qx_win::LiveCounters::snapshot().threads, before.threads + 1);

            // Hold permanent worker on dir_a; submitting dir_b spawns the elastic 2nd local worker
            // so dir_b completes immediately without waiting for dir_a!
            let _tok_a = pool.submit(0, 1, path_a);
            a_entered.wait();
            let _tok_b = pool.submit(1, 2, path_b);
            let ev_b = pool.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(
                ev_b,
                LoadEvent::Complete {
                    pane_id: 1,
                    generation: 2,
                    ..
                }
            ));

            release_a.wait();
            let ev_a = pool.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(
                ev_a,
                LoadEvent::Complete {
                    pane_id: 0,
                    generation: 1,
                    ..
                }
            ));

            // After the 80 ms elastic idle timeout, the burst worker self-reaps back to 1 thread.
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                let workers = pool.queue.jobs.lock().unwrap().live_local_workers;
                #[cfg(debug_assertions)]
                let counters_ok = qx_win::LiveCounters::snapshot().threads == before.threads + 1;
                #[cfg(not(debug_assertions))]
                let counters_ok = true;
                if workers == 1 && counters_ok {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                pool.queue.jobs.lock().unwrap().live_local_workers,
                1,
                "elastic burst worker must self-reap back to 1 idle worker"
            );
            #[cfg(debug_assertions)]
            assert_eq!(
                qx_win::LiveCounters::snapshot().threads,
                before.threads + 1,
                "elastic burst worker must self-reap back to 1 idle worker"
            );
        }

        wait_counters_return_to(before, Duration::from_secs(2));
    }

    #[test]
    fn repeated_folder_loads_return_handle_and_thread_counters_to_baseline() {
        let _lock = lock_counters();
        let dir = TempDir::create("qx-load-repeat");
        for i in 0..50usize {
            let _ = std::fs::File::create_new(dir.0.join(format!("item_{i:02}.dat"))).unwrap();
        }
        let path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();
        let before = qx_win::LiveCounters::snapshot();

        {
            let pool = IoPool::new(2, || {}).unwrap();
            for gen_id in 1..=40u64 {
                let _tok = pool.submit(0, gen_id, path.clone());
                let ev = pool.recv_timeout(Duration::from_secs(5)).unwrap();
                match ev {
                    LoadEvent::Complete {
                        generation, chunk, ..
                    } => {
                        assert_eq!(generation, gen_id);
                        assert_eq!(chunk.len(), 50);
                    }
                    other => panic!("unexpected event: {other:?}"),
                }
            }
        }

        wait_counters_return_to(before, Duration::from_secs(2));
    }

    /// Regression test: closing and reopening panes repeatedly with new pane IDs while a server's
    /// first open is stalled must never grow the server's pending queue beyond live pane count,
    /// and the last reopened pane's request completes once the first job is released.
    #[test]
    fn closing_and_reopening_panes_on_stalled_server_bounds_pending_queue() {
        let _lock = lock_counters();
        let before = qx_win::LiveCounters::snapshot();

        let dir = TempDir::create("qx-reopen-stalled");
        for i in 0..6usize {
            let _ = std::fs::File::create_new(dir.0.join(format!("f_{i}.txt"))).unwrap();
        }
        let real_dir = WidePath::from_os_str(dir.0.as_os_str()).unwrap();
        let unc_first = WidePath::from_str_path("\\\\reopen-stalled-server\\first").unwrap();
        let unc_reopen = WidePath::from_str_path("\\\\reopen-stalled-server\\reopen").unwrap();

        let first_entered = Arc::new(Barrier::new(2));
        let release_first = Arc::new(Barrier::new(2));
        let first_entered_hook = Arc::clone(&first_entered);
        let release_first_hook = Arc::clone(&release_first);
        let unc_first_m = unc_first.clone();
        let real_dir_hook = real_dir.clone();

        let open_hook: OpenHook = Arc::new(move |path, _cancel| {
            if *path == unc_first_m {
                first_entered_hook.wait();
                release_first_hook.wait();
            }
            let cstr = real_dir_hook.extended_cstr().unwrap();
            Some(open_directory_for_listing(&cstr))
        });

        {
            let pool = pool_with_hooks(
                1,
                TestHooks {
                    batch_hook: None,
                    open_hook: Some(open_hook),
                    ..TestHooks::default()
                },
            );

            // Hold pane 1 on the server.
            let _tok_first = pool.submit(1, 1, unc_first);
            first_entered.wait();

            // Simulate shrinking & restoring layout 10 times with fresh pane IDs (10..20).
            // Alternate between explicit `cancel_pane` on close and token-only `cancel()` so both
            // cleanup paths (on-close removal and pre-insert pruning) are verified.
            let mut prev: Option<(usize, CancelToken)> = None;
            for round in 0..10usize {
                if let Some((old_pane_id, old_tok)) = prev.take() {
                    old_tok.cancel();
                    if round % 2 == 0 {
                        pool.cancel_pane(old_pane_id);
                    }
                }
                let new_pane_id = 10 + round;
                let tok = pool.submit(new_pane_id, (100 + round) as u64, unc_reopen.clone());
                prev = Some((new_pane_id, tok));

                // At most 1 live reopened pane is pending (pane 1 is running); queue must never grow.
                let list = pool.net_workers.lock().unwrap();
                assert_eq!(list.len(), 1);
                assert!(
                    list[0].pending.len() <= 1,
                    "closed-pane cancelled entries leaked in pending queue: len={}",
                    list[0].pending.len()
                );
            }

            // Release the held first job; verify the last live pane (pane 19, gen 109) completes.
            release_first.wait();

            let mut first_done = false;
            let mut last_done = None;
            let deadline = Instant::now() + Duration::from_secs(5);
            while (!first_done || last_done.is_none()) && Instant::now() < deadline {
                if let Some(ev) = pool.recv_timeout(Duration::from_millis(200)) {
                    match ev {
                        LoadEvent::Complete {
                            pane_id: 1,
                            generation: 1,
                            chunk,
                            ..
                        } => {
                            assert_eq!(chunk.len(), 6);
                            first_done = true;
                        }
                        LoadEvent::Complete {
                            pane_id: 19,
                            generation: 109,
                            chunk,
                            ..
                        } => {
                            last_done = Some(chunk.len());
                        }
                        LoadEvent::Cancelled { .. } => {}
                        other => panic!("unexpected event: {other:?}"),
                    }
                }
            }
            assert!(first_done, "first job must complete when released");
            assert_eq!(
                last_done,
                Some(6),
                "last reopened live pane must complete with its listing"
            );
        }

        wait_counters_return_to(before, Duration::from_secs(2));
    }

    /// Fix 1 (round 2): Forces the exact elastic admission race deterministically (zero sleeps):
    /// 1. Waits via `idle_cv` until the sole permanent worker is asleep (`idle_local_workers == 1`).
    /// 2. Enqueues Job 1 (stalled in `open_hook`) while the idle worker has NOT yet reacquired the
    ///    queue lock (`idle_local_workers` is STILL 1, `pending.len() == 1`).
    /// 3. Submits Job 2 (healthy) via `pool.submit` while `idle_local_workers == 1` still holds:
    ///    `pending.len() (2) > idle_capacity (1)` MUST spawn the elastic burst worker immediately.
    /// 4. Permanent worker wakes and stalls in Job 1; Job 2 completes immediately on the elastic
    ///    worker without waiting for Job 1!
    #[test]
    fn elastic_worker_spawns_when_two_jobs_arrive_before_idle_worker_wakes() {
        let _lock = lock_counters();
        let before = qx_win::LiveCounters::snapshot();
        let dir_stall = TempDir::create("qx-race-stall");
        let dir_ok = TempDir::create("qx-race-ok");
        for i in 0..3usize {
            let _ = std::fs::File::create_new(dir_ok.0.join(format!("ok_{i}.txt"))).unwrap();
        }
        let path_stall = WidePath::from_os_str(dir_stall.0.as_os_str()).unwrap();
        let path_ok = WidePath::from_os_str(dir_ok.0.as_os_str()).unwrap();

        let stall_entered = Arc::new(Barrier::new(2));
        let stall_release = Arc::new(Barrier::new(2));
        let stall_entered_h = Arc::clone(&stall_entered);
        let stall_release_h = Arc::clone(&stall_release);
        let path_stall_m = path_stall.clone();

        let open_hook: OpenHook = Arc::new(move |p, _| {
            if *p == path_stall_m {
                stall_entered_h.wait();
                stall_release_h.wait();
            }
            None
        });

        {
            let pool = IoPool::build(
                1,
                2,
                Duration::from_millis(80),
                Arc::new(|| {}),
                TestHooks {
                    open_hook: Some(open_hook),
                    ..TestHooks::default()
                },
                OwnedThread::spawn,
            )
            .unwrap();

            // 1. Wait deterministically (via condvar, zero sleep) for permanent worker to sleep.
            {
                let mut g = pool.queue.jobs.lock().unwrap();
                while g.idle_local_workers < 1 {
                    g = pool.queue.idle_cv.wait(g).unwrap();
                }
                // 2. Enqueue Job 1 while permanent worker is still asleep (`idle_local_workers == 1`)
                //    without waking it yet, deterministically reproducing the window where Job 2
                //    arrives before the woken worker reacquires `queue.jobs`!
                g.pending.push_back(LoadJob {
                    pane_id: 0,
                    generation: 1,
                    path: path_stall,
                    kind: JobKind::Enumerate {
                        watch_registrar: None,
                    },
                    cancel: CancelToken::new(),
                });
            }

            // 3. Submit Job 2 through the real `pool.submit()` path while `idle_local_workers == 1`
            //    and `pending.len()` becomes 2. Must spawn the elastic worker AND wake worker 0!
            let _tok_ok = pool.submit(1, 2, path_ok);

            // 4. Permanent worker enters Job 1 and stalls; Job 2 MUST complete immediately on the
            //    elastic worker while Job 1 is still blocked!
            stall_entered.wait();
            let ev_ok = pool.recv_timeout(Duration::from_secs(2)).unwrap();
            match ev_ok {
                LoadEvent::Complete {
                    pane_id: 1,
                    generation: 2,
                    chunk,
                    ..
                } => assert_eq!(chunk.len(), 3),
                other => {
                    panic!("healthy Job 2 must complete while Job 1 is stalled, got {other:?}")
                }
            }

            stall_release.wait();
            let ev_stall = pool.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(
                ev_stall,
                LoadEvent::Complete {
                    pane_id: 0,
                    generation: 1,
                    ..
                }
            ));
        }

        wait_counters_return_to(before, Duration::from_secs(2));
    }

    /// Selection identity capture runs on an I/O worker, never on the submitting (UI) thread, and
    /// returns `None` (never a match) for an item it cannot open.
    #[test]
    fn selection_identity_capture_runs_off_the_submitting_thread() {
        let _lock = lock_counters();
        let dir = TempDir::create("qx-capture");
        std::fs::write(dir.0.join("a.txt"), b"a").unwrap();
        let seen = Arc::new(Mutex::new(None));
        let seen_hook = Arc::clone(&seen);
        let pool = pool_with_hooks(
            1,
            TestHooks {
                capture_hook: Some(Arc::new(move |id, tid| {
                    *seen_hook.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, tid));
                })),
                ..TestHooks::default()
            },
        );
        let parent = WidePath::from_os_str(dir.0.as_os_str()).unwrap();
        let names = vec![
            "a.txt".encode_utf16().collect(),
            "missing.txt".encode_utf16().collect(),
        ];
        let _token = pool.submit_identity_capture(7, 42, parent, None, names);
        match pool.recv_timeout(Duration::from_secs(5)) {
            Some(LoadEvent::SelectionCaptured {
                pane_id: 7,
                request_id: 42,
                identities,
            }) => {
                assert_eq!(identities.len(), 2);
                assert!(identities[0].is_some(), "{identities:?}");
                assert!(identities[1].is_none(), "{identities:?}");
            }
            other => panic!("expected SelectionCaptured, got {other:?}"),
        }
        let (id, tid) = seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .expect("capture hook must run");
        assert_eq!(id, 42);
        assert_ne!(tid, std::thread::current().id());
    }

    /// A cancelled capture is still answered with its own request ID (every item `None`), so the
    /// UI can release it instead of waiting forever.
    #[test]
    fn cancelled_identity_capture_is_answered_with_its_request_id() {
        let _lock = lock_counters();
        let dir = TempDir::create("qx-capture-cancel");
        std::fs::write(dir.0.join("a.txt"), b"a").unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let gate = Arc::clone(&release);
        let pool = pool_with_hooks(
            1,
            TestHooks {
                capture_hook: Some(Arc::new(move |id, _| {
                    while id == 1 && !gate.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                })),
                ..TestHooks::default()
            },
        );
        let parent = WidePath::from_os_str(dir.0.as_os_str()).unwrap();
        let names: Vec<Vec<u16>> = vec!["a.txt".encode_utf16().collect()];
        let _first = pool.submit_identity_capture(3, 1, parent.clone(), None, names.clone());
        let second = pool.submit_identity_capture(3, 2, parent, None, names);
        second.cancel();
        release.store(true, Ordering::Release);
        let mut answered = Vec::new();
        while answered.len() < 2 {
            match pool.recv_timeout(Duration::from_secs(5)) {
                Some(LoadEvent::SelectionCaptured {
                    request_id,
                    identities,
                    ..
                }) => answered.push((request_id, identities)),
                other => panic!("expected SelectionCaptured, got {other:?}"),
            }
        }
        answered.sort_by_key(|(id, _)| *id);
        assert!(answered[0].1[0].is_some(), "{answered:?}");
        assert_eq!(answered[1].0, 2);
        assert_eq!(answered[1].1.len(), 1);
        assert!(
            answered[1].1[0].is_none(),
            "cancelled capture must not verify"
        );
    }
}

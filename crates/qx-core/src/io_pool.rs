//! Fixed background I/O pool for off-UI-thread directory enumeration with reliable cancellation,
//! network/remote-drive isolation, immediate self-reaping, and bounded shutdown
//! (docs/architecture.md §2.2).

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use qx_win::fs::{
    DIR_BUFFER_U64_LEN, DirBatchEvent, EnumStatus, enumerate_directory_batches,
    open_directory_for_listing,
};
use qx_win::{OwnedThread, WinError, WinHandle};

use crate::{Error, Listing, WidePath};

/// Default fixed local worker count per docs/architecture.md §2.2.
pub const DEFAULT_IO_WORKERS: usize = 2;

/// Maximum concurrent active (uncancelled) network/UNC workers per docs/architecture.md §2.2.
pub const MAX_NETWORK_WORKERS: usize = 4;

/// Hard ceiling on total live network threads (including cancelled threads still unwinding from
/// dead SMB servers) so cancelled loads do not block new healthy shares while still bounding
/// thread count under pathological dead-server churn.
const MAX_TOTAL_NETWORK_THREADS: usize = MAX_NETWORK_WORKERS * 2;

/// Folders smaller than this threshold are delivered as one complete listing so they never flicker.
const STREAMING_THRESHOLD_ENTRIES: usize = 5_000;

/// Minimum interval between incremental UI batch notifications for large or slow folders.
const BATCH_INTERVAL: Duration = Duration::from_millis(50);

/// Maximum time `IoPool::drop` waits for any worker (local or network) stuck in an uninterruptible
/// kernel call before detaching it so app shutdown never hangs forever.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(250);

/// Maximum time a per-job cancel-retry helper keeps nudging `CancelSynchronousIo` during normal
/// operation when a cancel raced right before a blocking kernel call.
const CANCEL_RETRY_TIMEOUT: Duration = Duration::from_secs(5);

/// Win32 `ERROR_SEM_TIMEOUT` used when network worker slots are saturated.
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
}

/// Cancellation handle returned for every queued load job.
#[derive(Clone)]
pub struct CancelToken {
    state: Arc<CancelState>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            state: Arc::new(CancelState {
                cancelled: AtomicBool::new(false),
                inner: Mutex::new(CancelInner {
                    active_thread: None,
                    retry_active: false,
                }),
                left_job: Condvar::new(),
            }),
        }
    }

    /// Marks this job cancelled and issues `CancelSynchronousIo` if a worker is currently running
    /// this job.
    ///
    /// If `CancelSynchronousIo` reports `Ok(false)` (`ERROR_NOT_FOUND`, meaning cancel landed in
    /// the narrow window between the worker's flag check and entering the blocking kernel call),
    /// spawns a short-lived self-reaping per-job retry helper that retries `CancelSynchronousIo`
    /// until the job leaves its blocking call (stopping immediately on job exit).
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
                        // retry until this specific job exits its blocking call.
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

/// Spawns a self-reaping per-job cancel-retry helper that nudges `CancelSynchronousIo` while
/// `state.inner.active_thread` remains `Some`, exiting immediately once the job leaves its
/// blocking call (zero lingering threads or handles).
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

        let deadline = Instant::now() + CANCEL_RETRY_TIMEOUT;
        let mut inner = state_worker.inner.lock().unwrap_or_else(|e| e.into_inner());
        while inner.active_thread.is_some() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait_for = (deadline - now).min(Duration::from_millis(2));
            let (next, _) = state_worker
                .left_job
                .wait_timeout(inner, wait_for)
                .unwrap_or_else(|e| e.into_inner());
            inner = next;

            let Some(ref handle) = inner.active_thread else {
                break;
            };
            match handle.cancel_synchronous_io() {
                Ok(true) => {
                    // Kernel I/O was cancelled; wait briefly for the worker to unwind and clear
                    // `active_thread` (continuing to retry only if another syscall starts).
                    let (next, _) = state_worker
                        .left_job
                        .wait_timeout(inner, Duration::from_millis(25))
                        .unwrap_or_else(|e| e.into_inner());
                    inner = next;
                }
                Ok(false) => {
                    // Still pre-syscall; loop will retry in 2 ms until it enters or exits.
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
    /// Load was cancelled because the pane navigated away or closed.
    Cancelled { pane_id: usize, generation: u64 },
}

struct LoadJob {
    pane_id: usize,
    generation: u64,
    path: WidePath,
    cancel: CancelToken,
}

struct SharedQueue {
    jobs: Mutex<QueueInner>,
    wake: Condvar,
}

struct QueueInner {
    pending: VecDeque<LoadJob>,
    active_tokens: Vec<CancelToken>,
    shutdown: bool,
}

struct LocalWorkerSlot {
    done: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<OwnedThread<()>>,
}

struct NetWorkerSlot {
    id: u64,
    cancel: CancelToken,
    done: (Mutex<bool>, Condvar),
    handle: Mutex<Option<OwnedThread<()>>>,
}

type WakeCallback = Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
type BatchHook = Arc<dyn Fn(usize, u64) + Send + Sync>;

#[cfg(test)]
type OpenHook =
    Arc<dyn Fn(&WidePath, &CancelToken) -> Option<Result<WinHandle, WinError>> + Send + Sync>;

#[derive(Clone, Default)]
struct TestHooks {
    #[cfg(test)]
    batch_hook: Option<BatchHook>,
    #[cfg(test)]
    open_hook: Option<OpenHook>,
}

/// Fixed-size local worker pool + capped self-reaping network workers.
///
/// Local folders run on fixed local workers; UNC shares and mapped network drives (`DRIVE_REMOTE`)
/// run on capped on-demand network workers that self-reap immediately on completion. On drop, all
/// workers (local and network) are cancelled and awaited with a bounded timeout so app shutdown
/// never hangs on an uninterruptible kernel call regardless of path form.
pub struct IoPool {
    queue: Arc<SharedQueue>,
    workers: Vec<LocalWorkerSlot>,
    net_workers: Arc<Mutex<Vec<Arc<NetWorkerSlot>>>>,
    next_net_id: AtomicU64,
    tx: mpsc::Sender<LoadEvent>,
    notify_ui: WakeCallback,
    rx: mpsc::Receiver<LoadEvent>,
    hooks: TestHooks,
}

impl IoPool {
    /// Creates an I/O pool with `worker_count` fixed local threads and a `notify_ui` callback
    /// invoked after each `LoadEvent` is enqueued (e.g. `PostMessageW(hwnd, WM_APP_LOADED, 0, 0)`).
    pub fn new(
        worker_count: usize,
        notify_ui: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        Self::build(
            worker_count,
            Arc::new(notify_ui),
            TestHooks::default(),
            OwnedThread::spawn,
        )
    }

    fn build<S>(
        worker_count: usize,
        notify_ui: WakeCallback,
        hooks: TestHooks,
        mut spawner: S,
    ) -> Result<Self, Error>
    where
        S: FnMut(String, Box<dyn FnOnce() + Send + 'static>) -> io::Result<OwnedThread<()>>,
    {
        let count = worker_count.max(1);
        let queue = Arc::new(SharedQueue {
            jobs: Mutex::new(QueueInner {
                pending: VecDeque::new(),
                active_tokens: Vec::new(),
                shutdown: false,
            }),
            wake: Condvar::new(),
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
    /// UNC paths and mapped network drives (`DRIVE_REMOTE`) are routed to capped self-reaping
    /// network workers so stalled servers never block fixed local workers.
    pub fn submit(&self, pane_id: usize, generation: u64, path: WidePath) -> CancelToken {
        let cancel = CancelToken::new();
        if path.is_network() {
            self.submit_network(pane_id, generation, path, cancel.clone());
            return cancel;
        }
        let job = LoadJob {
            pane_id,
            generation,
            path,
            cancel: cancel.clone(),
        };
        let mut guard = self.queue.jobs.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending.push_back(job);
        self.queue.wake.notify_one();
        cancel
    }

    fn submit_network(&self, pane_id: usize, generation: u64, path: WidePath, cancel: CancelToken) {
        let mut slots = self.net_workers.lock().unwrap_or_else(|e| e.into_inner());
        // Count ONLY uncancelled active jobs for normal slot admission so cancelled loads that are
        // unwinding cannot reject healthy new shares, while keeping a hard ceiling on total threads.
        let active_uncancelled = slots.iter().filter(|s| !s.cancel.is_cancelled()).count();
        if active_uncancelled >= MAX_NETWORK_WORKERS || slots.len() >= MAX_TOTAL_NETWORK_THREADS {
            drop(slots);
            let err = Error::io("open_network", path.to_lossy_utf8(), ERROR_SEM_TIMEOUT);
            log::warn!(
                "network worker cap reached (active={active_uncancelled}, max={MAX_NETWORK_WORKERS}): {err}"
            );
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
            cancel: cancel.clone(),
            done: (Mutex::new(false), Condvar::new()),
            handle: Mutex::new(None),
        });

        let slot_worker = Arc::clone(&slot);
        let net_workers_ref = Arc::clone(&self.net_workers);
        let tx = self.tx.clone();
        let notify = Arc::clone(&self.notify_ui);
        let hooks = self.hooks.clone();
        let job = LoadJob {
            pane_id,
            generation,
            path,
            cancel,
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
            execute_job(job, self_thread.as_ref(), &mut buf, &tx, &notify, &hooks);
            drop(self_thread);

            // Immediately remove ourselves from `net_workers` and close our own OS JoinHandle so
            // no thread handle lingers after completion (even with no further network requests).
            {
                let mut list = net_workers_ref.lock().unwrap_or_else(|e| e.into_inner());
                list.retain(|s| s.id != slot_worker.id);
            }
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
                slots.push(slot);
            }
            Err(e) => {
                drop(handle_guard);
                drop(slots);
                let err = Error::io(
                    "spawn_network_worker",
                    name,
                    e.raw_os_error().unwrap_or(1) as u32,
                );
                log::warn!("{err}");
                send_event(
                    &self.tx,
                    &self.notify_ui,
                    LoadEvent::Error {
                        pane_id,
                        generation,
                        error: err,
                    },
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

        // 2. Snapshot and cancel all active network workers as well.
        let net_slots = {
            let mut guard = self.net_workers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for slot in &net_slots {
            slot.cancel.cancel();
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

        for slot in &net_slots {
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
                    let _ = slot.cancel.retry_cancel_io();
                }
            }
            let is_done = *finished;
            drop(finished);
            if let Some(thread) = slot.handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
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
                    break None;
                }
                guard = queue.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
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

fn open_dir_with_hooks(
    path: &WidePath,
    cancel: &CancelToken,
    hooks: &TestHooks,
) -> Result<WinHandle, WinError> {
    #[cfg(test)]
    if let Some(ref open_hook) = hooks.open_hook
        && let Some(res) = open_hook(path, cancel)
    {
        return res;
    }
    let _ = (cancel, hooks);
    let ext_cstr = path.extended_cstr().map_err(|_| WinError(87))?;
    open_directory_for_listing(&ext_cstr)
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
            LoadEvent::Cancelled {
                pane_id: job.pane_id,
                generation: job.generation,
            },
        );
        return;
    };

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
                #[cfg(test)]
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
    use std::sync::atomic::AtomicUsize;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    /// Serializes tests that assert process-wide debug resource counters or OS handle counts.
    static IO_COUNTER_LOCK: Mutex<()> = Mutex::new(());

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
        IoPool::build(workers, Arc::new(|| {}), hooks, OwnedThread::spawn).unwrap()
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
        let _lock = IO_COUNTER_LOCK.lock().unwrap();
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

    /// Reproduces the exact pre-syscall cancellation race WITHOUT any retry loop or flag polling
    /// in the test:
    /// 1. Worker passes `enter_worker` and the pre-open `is_cancelled()` check.
    /// 2. Right before entering a REAL kernel blocking `ReadFile` on an anonymous pipe, the test
    ///    calls `token.cancel()` ONCE (so immediate `CancelSynchronousIo` gets `ERROR_NOT_FOUND`).
    /// 3. Worker enters `ReadFile` (nobody ever writes to the pipe; pool is NOT closed).
    /// 4. `IoPool`'s own per-job cancel-retry helper aborts `ReadFile` via `CancelSynchronousIo`,
    ///    the job emits `LoadEvent::Cancelled` promptly, and a healthy UNC share is admitted and
    ///    succeeds immediately even if 4 such jobs were cancelled.
    #[test]
    fn cancel_right_before_blocking_kernel_io_unblocks_and_frees_network_slots() {
        let _lock = IO_COUNTER_LOCK.lock().unwrap();
        let before = qx_win::LiveCounters::snapshot();

        let healthy_dir = TempDir::create("qx-healthy-unc-target");
        for i in 0..5usize {
            let _ = std::fs::File::create_new(healthy_dir.0.join(format!("ok_{i}.txt"))).unwrap();
        }
        let healthy_local_path = WidePath::from_os_str(healthy_dir.0.as_os_str()).unwrap();
        let slow_unc = WidePath::from_str_path("\\\\slow-race-server\\share").unwrap();
        let healthy_unc = WidePath::from_str_path("\\\\healthy-server\\share").unwrap();

        // Keep 4 real blocking pipes alive for the entire test (server never answers!).
        let mut pipes_write = Vec::new();
        let pipes_read: Arc<Mutex<Vec<WinHandle>>> = Arc::new(Mutex::new(Vec::new()));
        for _ in 0..MAX_NETWORK_WORKERS {
            let (r, w) = qx_win::handle::create_blocking_pipe().unwrap();
            pipes_read.lock().unwrap().push(r);
            pipes_write.push(w);
        }

        // Synchronize all 4 slow UNC jobs to pause right AFTER the pre-open flag check and RIGHT
        // BEFORE entering the real blocking `ReadFile` syscall.
        let ready_to_block = Arc::new(Barrier::new(MAX_NETWORK_WORKERS + 1));
        let enter_kernel_io = Arc::new(Barrier::new(MAX_NETWORK_WORKERS + 1));
        let ready_hook = Arc::clone(&ready_to_block);
        let enter_hook = Arc::clone(&enter_kernel_io);
        let reads_hook = Arc::clone(&pipes_read);
        let healthy_real_path = healthy_local_path.clone();
        let slow_unc_match = slow_unc.clone();

        let open_hook: OpenHook = Arc::new(move |path, _cancel| {
            if *path == slow_unc_match {
                let read_end = reads_hook.lock().unwrap().pop().unwrap();
                // Signal test: we are right before the blocking syscall (NO cancel polling here!).
                ready_hook.wait();
                // Wait for test to call `token.cancel()` ONCE BEFORE we enter `ReadFile`!
                enter_hook.wait();
                // Enter a REAL blocking Win32 kernel read. Only `CancelSynchronousIo` can wake it!
                let err = read_end
                    .read_one_byte()
                    .expect_err("pipe write end is never written to");
                return Some(Err(err));
            }
            // Healthy UNC share opens the temp directory so it completes with 5 real entries.
            let cstr = healthy_real_path.extended_cstr().unwrap();
            Some(open_directory_for_listing(&cstr))
        });

        {
            let pool = pool_with_hooks(
                1,
                TestHooks {
                    batch_hook: None,
                    open_hook: Some(open_hook),
                },
            );

            // Launch MAX_NETWORK_WORKERS (4) slow UNC loads.
            let mut tokens = Vec::new();
            for i in 0..MAX_NETWORK_WORKERS {
                tokens.push(pool.submit(i, (i + 1) as u64, slow_unc.clone()));
            }

            // Wait until all 4 workers are right before entering `ReadFile`.
            ready_to_block.wait();

            // Cancel all 4 ONCE right BEFORE they enter `ReadFile` (no retry loop in the test!).
            for tok in &tokens {
                tok.cancel();
            }

            // Release all 4 workers into their blocking kernel `ReadFile` calls.
            enter_kernel_io.wait();

            // Immediately submit a 5th healthy UNC load (pool still open, pipe never written!).
            let _healthy_tok = pool.submit(99, 100, healthy_unc);

            let mut cancelled_count = 0usize;
            let mut healthy_entries = None;
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if let Some(ev) = pool.recv_timeout(Duration::from_millis(200)) {
                    match ev {
                        LoadEvent::Cancelled { generation, .. }
                            if (1..=MAX_NETWORK_WORKERS as u64).contains(&generation) =>
                        {
                            cancelled_count += 1;
                        }
                        LoadEvent::Complete {
                            pane_id: 99,
                            generation: 100,
                            chunk,
                            ..
                        } => {
                            healthy_entries = Some(chunk.len());
                        }
                        other => panic!("unexpected event: {other:?}"),
                    }
                    if cancelled_count == MAX_NETWORK_WORKERS && healthy_entries.is_some() {
                        break;
                    }
                }
            }

            // Close pipe write ends AFTER verifying cancellation (so pipes never woke the reads!).
            drop(pipes_write);

            assert_eq!(
                cancelled_count, MAX_NETWORK_WORKERS,
                "all 4 pre-syscall cancelled UNC jobs must abort promptly without pool shutdown"
            );
            assert_eq!(
                healthy_entries,
                Some(5),
                "healthy UNC share must be admitted and complete promptly"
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
        let _lock = IO_COUNTER_LOCK.lock().unwrap();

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
        let _lock = IO_COUNTER_LOCK.lock().unwrap();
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
        let _lock = IO_COUNTER_LOCK.lock().unwrap();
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
        drop(pool);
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
        let _lock = IO_COUNTER_LOCK.lock().unwrap();
        let before = qx_win::LiveCounters::snapshot();

        let spawned = AtomicUsize::new(0);
        let t0 = Instant::now();
        let res = IoPool::build(2, Arc::new(|| {}), TestHooks::default(), |name, f| {
            let idx = spawned.fetch_add(1, Ordering::AcqRel);
            if idx == 1 {
                Err(io::Error::from_raw_os_error(8)) // ERROR_NOT_ENOUGH_MEMORY
            } else {
                OwnedThread::spawn(name, f)
            }
        });

        assert!(res.is_err(), "second worker spawn failure must return Err");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "constructor hung instead of waking started worker on spawn failure"
        );

        wait_counters_return_to(before, Duration::from_secs(2));
    }

    #[test]
    fn repeated_folder_loads_return_handle_and_thread_counters_to_baseline() {
        let _lock = IO_COUNTER_LOCK.lock().unwrap();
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
}

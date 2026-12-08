//! Fixed background I/O pool for off-UI-thread directory enumeration with cancellation
//! and network-worker isolation (docs/architecture.md §2.2).

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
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

/// Maximum concurrent on-demand network/UNC workers per docs/architecture.md §2.2.
pub const MAX_NETWORK_WORKERS: usize = 4;

/// Folders smaller than this threshold are delivered as one complete listing so they never flicker.
const STREAMING_THRESHOLD_ENTRIES: usize = 5_000;

/// Minimum interval between incremental UI batch notifications for large or slow folders.
const BATCH_INTERVAL: Duration = Duration::from_millis(50);

/// Maximum time `IoPool::drop` waits for a stalled UNC worker before detaching it so app
/// shutdown never hangs forever (docs/architecture.md §2.2 & §4.4).
const NETWORK_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(250);

/// Win32 `ERROR_SEM_TIMEOUT` used when all network worker slots are busy with stalled servers.
const ERROR_SEM_TIMEOUT: u32 = 121;

struct CancelState {
    cancelled: AtomicBool,
    /// Holds the executing worker's thread handle ONLY while THIS specific job is active.
    /// Guarded by a `Mutex` so `cancel()` cannot race with job completion and cancel a later
    /// unrelated job on the same worker thread.
    active_thread: Mutex<Option<Arc<WinHandle>>>,
}

/// Cancellation handle returned for every queued load job.
#[derive(Clone)]
pub struct CancelToken {
    inner: Arc<CancelState>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancelState {
                cancelled: AtomicBool::new(false),
                active_thread: Mutex::new(None),
            }),
        }
    }

    /// Marks this job cancelled and issues `CancelSynchronousIo` if a worker is currently running
    /// this job. Logs any unexpected Win32 error instead of discarding it.
    pub fn cancel(&self) {
        let guard = self
            .inner
            .active_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.inner.cancelled.store(true, Ordering::Release);
        if let Some(ref thread_handle) = *guard
            && let Err(err) = thread_handle.cancel_synchronous_io()
        {
            log::warn!("CancelSynchronousIo failed during job cancellation: {err}");
        }
    }

    /// Re-issues `CancelSynchronousIo` if this job is still active on a worker thread (covers the
    /// narrow window where `cancel()` ran right before the worker entered a blocking kernel call).
    /// Returns `true` if the job is still registered on a worker.
    pub fn retry_cancel_io(&self) -> bool {
        let guard = self
            .inner
            .active_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref thread_handle) = *guard {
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
        self.inner.cancelled.load(Ordering::Acquire)
    }

    fn flag(&self) -> &AtomicBool {
        &self.inner.cancelled
    }

    /// Registers `worker_thread` as actively executing this job. Returns `None` if already cancelled.
    fn enter_worker(&self, worker_thread: Option<&Arc<WinHandle>>) -> Option<ActiveJobGuard<'_>> {
        let mut guard = self
            .inner
            .active_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.inner.cancelled.load(Ordering::Acquire) {
            return None;
        }
        *guard = worker_thread.cloned();
        drop(guard);
        Some(ActiveJobGuard { state: &self.inner })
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
        let mut guard = self
            .state
            .active_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = None;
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

struct NetWorkerSlot {
    cancel: CancelToken,
    done: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<OwnedThread<()>>,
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

/// Fixed-size local worker pool + capped on-demand UNC/network workers.
///
/// Local folders always run on the fixed local workers so stalled network/UNC paths can never
/// block local navigation. On drop, local workers are joined cleanly and any network worker stuck
/// in an uninterruptible kernel call is detached after a bounded timeout so shutdown never hangs.
pub struct IoPool {
    queue: Arc<SharedQueue>,
    workers: Vec<OwnedThread<()>>,
    net_workers: Mutex<Vec<NetWorkerSlot>>,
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
            let name = format!("qx-io-{i}");
            let spawn_res = spawner(
                name.clone(),
                Box::new(move || {
                    worker_loop(&q, &tx_i, &notify_i, &hooks_i);
                }),
            );
            match spawn_res {
                Ok(thread) => workers.push(thread),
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
            net_workers: Mutex::new(Vec::new()),
            tx,
            notify_ui,
            rx,
            hooks,
        })
    }

    /// Queues a directory load for `pane_id` at `generation` and returns its `CancelToken`.
    ///
    /// UNC paths are routed to capped on-demand network workers so stalled servers never block
    /// the fixed local workers.
    pub fn submit(&self, pane_id: usize, generation: u64, path: WidePath) -> CancelToken {
        let cancel = CancelToken::new();
        if path.is_unc() {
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
        // Reap any completed network workers before checking the cap.
        reap_finished_net_workers(&mut slots);

        if slots.len() >= MAX_NETWORK_WORKERS {
            drop(slots);
            let err = Error::io("open_network", path.to_lossy_utf8(), ERROR_SEM_TIMEOUT);
            log::warn!("network worker cap ({MAX_NETWORK_WORKERS}) reached: {err}");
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

        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_worker = Arc::clone(&done);
        let tx = self.tx.clone();
        let notify = Arc::clone(&self.notify_ui);
        let hooks = self.hooks.clone();
        let job = LoadJob {
            pane_id,
            generation,
            path,
            cancel: cancel.clone(),
        };

        let name = format!("qx-net-{pane_id}-{generation}");
        match OwnedThread::spawn(name.clone(), move || {
            let self_thread = WinHandle::open_current_thread().ok().map(Arc::new);
            let mut buf = vec![0u64; DIR_BUFFER_U64_LEN];
            execute_job(job, self_thread.as_ref(), &mut buf, &tx, &notify, &hooks);
            let (lock, cvar) = &*done_worker;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            *finished = true;
            cvar.notify_all();
        }) {
            Ok(thread) => {
                slots.push(NetWorkerSlot {
                    cancel,
                    done,
                    thread: Some(thread),
                });
            }
            Err(e) => {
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

fn reap_finished_net_workers(slots: &mut Vec<NetWorkerSlot>) {
    let mut i = 0;
    while i < slots.len() {
        let is_done = {
            let (lock, _) = &*slots[i].done;
            *lock.lock().unwrap_or_else(|e| e.into_inner())
        };
        if is_done {
            let mut slot = slots.swap_remove(i);
            if let Some(t) = slot.thread.take() {
                let _ = t.join();
            }
        } else {
            i += 1;
        }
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

        // 2. Join fixed local workers cleanly.
        self.workers.clear();

        // 3. Cancel all on-demand network workers and wait with a bounded timeout so a dead SMB
        //    server can never hang app shutdown forever (docs/architecture.md §2.2 & §4.4).
        let mut net_slots = {
            let mut guard = self.net_workers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for slot in &net_slots {
            slot.cancel.cancel();
        }
        let deadline = Instant::now() + NETWORK_SHUTDOWN_TIMEOUT;
        for slot in &mut net_slots {
            let (lock, cvar) = &*slot.done;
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
            if let Some(thread) = slot.thread.take() {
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
            .position(|t| Arc::ptr_eq(&t.inner, &tok_ref.inner))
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

    /// Serializes tests that assert process-wide debug resource counters return to baseline.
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

    #[test]
    fn cancelling_big_folder_load_stops_old_job_and_completes_new_folder() {
        let _lock = IO_COUNTER_LOCK.lock().unwrap();
        let before = qx_win::LiveCounters::snapshot();

        // Create a multi-batch synthetic folder (> 64 KiB of FILE_FULL_DIR_INFO records).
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

        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.threads, before.threads);
        assert_eq!(after.handles(), before.handles());
    }

    #[test]
    fn cancel_before_and_during_blocking_open_and_stalled_unc_never_blocks_local_load() {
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
        let release_hook = Arc::new(AtomicBool::new(false));
        let release_hook_clone = Arc::clone(&release_hook);

        let open_hook: OpenHook = Arc::new(move |path, cancel| {
            if path.is_unc() {
                unc_entered_hook.fetch_add(1, Ordering::AcqRel);
                // Simulate a blocking network open that polls cancellation (like CancelSynchronousIo).
                while !cancel.is_cancelled() && !release_hook_clone.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                return Some(Err(WinError(995))); // ERROR_OPERATION_ABORTED
            }
            local_open_calls_hook.fetch_add(1, Ordering::AcqRel);
            None
        });

        {
            // Single local worker to also verify cancelling job 1 before open does not taint job 2.
            let pool = pool_with_hooks(
                1,
                TestHooks {
                    batch_hook: None,
                    open_hook: Some(open_hook),
                },
            );

            // 1. Start two deliberately stalled UNC loads.
            let tok_unc_a = pool.submit(1, 10, unc_a);
            let tok_unc_b = pool.submit(2, 11, unc_b);

            let wait_start = Instant::now();
            while unc_entered.load(Ordering::Acquire) < 2
                && wait_start.elapsed() < Duration::from_secs(3)
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                unc_entered.load(Ordering::Acquire),
                2,
                "both UNC loads should be stalled in open hook"
            );

            // 2. While BOTH UNC loads are stalled, submit a local load: it must complete promptly!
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
            assert!(
                t0.elapsed() < Duration::from_secs(1),
                "stalled UNC loads delayed local folder load"
            );

            // 3. Cancel BEFORE blocking open: enqueue a pre-cancelled job by holding the queue lock
            //    briefly or cancelling immediately; verify next job on the same worker still succeeds!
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
                count_before_precancel,
                "pre-cancelled job must not invoke open"
            );

            // Next job on the exact same worker must NOT be affected by the previous cancellation.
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

            // 4. Cancel DURING the blocking UNC loads and verify both emit Cancelled promptly.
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
            assert_eq!(
                unc_cancelled, 2,
                "both blocking UNC loads must cancel promptly"
            );
        }

        release_hook.store(true, Ordering::Release);
        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.threads, before.threads);
        assert_eq!(after.handles(), before.handles());
    }

    #[test]
    fn shutdown_does_not_hang_on_uninterruptible_unc_worker() {
        let _lock = IO_COUNTER_LOCK.lock().unwrap();
        let unc = WidePath::from_str_path("\\\\dead-server\\share").unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let entered_hook = Arc::clone(&entered);
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let release_hook = Arc::clone(&release);

        let open_hook: OpenHook = Arc::new(move |_path, _cancel| {
            entered_hook.store(true, Ordering::Release);
            // Deliberately ignore cancel to simulate an uninterruptible dead-SMB kernel call.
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
        let _tok = pool.submit(0, 1, unc);
        while !entered.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(5));
        }

        let t0 = Instant::now();
        drop(pool);
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "IoPool::drop hung waiting on a stuck UNC worker ({:?})",
            t0.elapsed()
        );

        // Cleanly release the simulated stuck thread so it exits before test teardown.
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

        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.threads, before.threads);
        assert_eq!(after.handles(), before.handles());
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

        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.handles(), before.handles());
        assert_eq!(after.threads, before.threads);
    }
}

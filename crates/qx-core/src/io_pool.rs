//! Fixed background I/O pool for off-UI-thread directory enumeration with cancellation
//! (docs/architecture.md §2.2).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use qx_win::fs::{
    DIR_BUFFER_U64_LEN, DirBatchEvent, EnumStatus, enumerate_directory_batches,
    open_directory_for_listing,
};
use qx_win::{OwnedThread, WinHandle};

use crate::{Error, Listing, WidePath};

/// Default fixed worker count per docs/architecture.md §2.2.
pub const DEFAULT_IO_WORKERS: usize = 2;

/// Folders smaller than this threshold are delivered as one complete listing so they never flicker.
const STREAMING_THRESHOLD_ENTRIES: usize = 5_000;

/// Minimum interval between incremental UI batch notifications for large or slow folders.
const BATCH_INTERVAL: Duration = Duration::from_millis(50);

struct CancelState {
    cancelled: AtomicBool,
    /// Holds the executing worker's thread handle ONLY while a blocking Win32 call for this
    /// exact job is active. Guarded by a `Mutex` so `cancel()` cannot race with job completion
    /// and cancel a later unrelated job on the same worker thread.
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

    /// Marks the job cancelled and issues `CancelSynchronousIo` if a worker is currently inside
    /// a blocking kernel call for this job.
    pub fn cancel(&self) {
        let guard = self
            .inner
            .active_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.inner.cancelled.store(true, Ordering::Release);
        if let Some(ref thread_handle) = *guard {
            let _ = thread_handle.cancel_synchronous_io();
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
    shutdown: bool,
}

type WakeCallback = Arc<dyn Fn() + Send + Sync>;
type BatchHook = Arc<dyn Fn(usize, u64) + Send + Sync>;

/// Fixed-size worker pool that enumerates directories off the UI thread.
///
/// Joining every `OwnedThread` in `Drop` guarantees zero leaked threads or thread handles.
pub struct IoPool {
    queue: Arc<SharedQueue>,
    workers: Vec<OwnedThread<()>>,
    rx: mpsc::Receiver<LoadEvent>,
}

impl IoPool {
    /// Creates an I/O pool with `worker_count` threads and a `notify_ui` callback invoked after
    /// each `LoadEvent` is enqueued (e.g. `PostMessageW(hwnd, WM_APP_LOADED, 0, 0)`).
    pub fn new(
        worker_count: usize,
        notify_ui: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        Self::new_with_hook(worker_count, Arc::new(notify_ui), None)
    }

    fn new_with_hook(
        worker_count: usize,
        notify_ui: WakeCallback,
        batch_hook: Option<BatchHook>,
    ) -> Result<Self, Error> {
        let count = worker_count.max(1);
        let queue = Arc::new(SharedQueue {
            jobs: Mutex::new(QueueInner {
                pending: VecDeque::new(),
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
            let hook_i = batch_hook.clone();
            let thread = OwnedThread::spawn(format!("qx-io-{i}"), move || {
                worker_loop(&q, &tx_i, &notify_i, hook_i.as_deref());
            })
            .map_err(|e| {
                Error::io(
                    "spawn_io_worker",
                    format!("qx-io-{i}"),
                    e.raw_os_error().unwrap_or(1) as u32,
                )
            })?;
            workers.push(thread);
        }

        Ok(Self { queue, workers, rx })
    }

    /// Queues a directory load for `pane_id` at `generation` and returns its `CancelToken`.
    pub fn submit(&self, pane_id: usize, generation: u64, path: WidePath) -> CancelToken {
        let cancel = CancelToken::new();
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
        {
            let mut guard = self.queue.jobs.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            // Cancel any queued jobs that have not started yet.
            for job in guard.pending.drain(..) {
                job.cancel.cancel();
            }
            self.queue.wake.notify_all();
        }
        // Dropping `OwnedThread` joins every worker thread cleanly before `IoPool::drop` returns.
        self.workers.clear();
    }
}

fn worker_loop(
    queue: &SharedQueue,
    tx: &mpsc::Sender<LoadEvent>,
    notify_ui: &WakeCallback,
    batch_hook: Option<&(dyn Fn(usize, u64) + Send + Sync)>,
) {
    // Open a handle to this worker thread once so `CancelToken::cancel` can call `CancelSynchronousIo`.
    // Dropped cleanly when the worker exits.
    let self_thread = WinHandle::open_current_thread().ok().map(Arc::new);
    let mut buf = vec![0u64; DIR_BUFFER_U64_LEN];

    loop {
        let job = {
            let mut guard = queue.jobs.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(j) = guard.pending.pop_front() {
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

        execute_job(
            job,
            self_thread.as_ref(),
            &mut buf,
            tx,
            notify_ui,
            batch_hook,
        );
    }
}

fn send_event(tx: &mpsc::Sender<LoadEvent>, notify_ui: &WakeCallback, event: LoadEvent) {
    if tx.send(event).is_ok() {
        notify_ui();
    }
}

fn execute_job(
    job: LoadJob,
    self_thread: Option<&Arc<WinHandle>>,
    buf: &mut [u64],
    tx: &mpsc::Sender<LoadEvent>,
    notify_ui: &WakeCallback,
    batch_hook: Option<&(dyn Fn(usize, u64) + Send + Sync)>,
) {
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

    let ext_nul = job.path.extended_nul();
    let dir_handle = match open_directory_for_listing(&ext_nul) {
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
                if let Some(hook) = batch_hook {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Barrier;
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

    #[test]
    fn cancelling_big_folder_load_stops_old_job_and_completes_new_folder() {
        let _lock = IO_COUNTER_LOCK.lock().unwrap();
        let before = qx_win::LiveCounters::snapshot();

        // Create a multi-batch synthetic folder (> 64 KiB of FILE_FULL_DIR_INFO records,
        // ~140 bytes per entry -> 2,500 files takes ~5-6 OS batches).
        let big_dir = TempDir::create("qx-cancel-big");
        for i in 0..2_500usize {
            let name = format!("synthetic_large_folder_entry_{i:05}_보고서.txt");
            let _ = std::fs::File::create_new(big_dir.0.join(name)).unwrap();
        }
        let small_dir = TempDir::create("qx-cancel-small");
        for i in 0..10usize {
            let _ = std::fs::File::create_new(small_dir.0.join(format!("small_{i}.txt"))).unwrap();
        }

        // Pause the worker after its very first 64 KiB batch of generation 1 so we can
        // deterministically navigate the pane away mid-load and verify cancellation.
        let batch1_entered = Arc::new(Barrier::new(2));
        let allow_resume = Arc::new(Barrier::new(2));
        let hook_entered = Arc::clone(&batch1_entered);
        let hook_resume = Arc::clone(&allow_resume);
        let paused_once = Arc::new(AtomicBool::new(false));
        let hook: BatchHook = Arc::new(move |_pane_id, generation| {
            if generation == 1 && !paused_once.swap(true, Ordering::AcqRel) {
                hook_entered.wait();
                hook_resume.wait();
            }
        });

        {
            let pool = IoPool::new_with_hook(2, Arc::new(|| {}), Some(hook)).unwrap();
            let big_path = WidePath::from_os_str(big_dir.0.as_os_str()).unwrap();
            let small_path = WidePath::from_os_str(small_dir.0.as_os_str()).unwrap();

            // Start loading the big folder at generation 1.
            let token1 = pool.submit(0, 1, big_path);
            // Wait until the worker has read the first 64 KiB batch and is mid-load.
            batch1_entered.wait();

            // Pane navigates away: cancel generation 1 and start generation 2.
            token1.cancel();
            let _token2 = pool.submit(0, 2, small_path);
            // Let the worker resume and observe the cancel flag between batches.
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

        // After IoPool drops, all worker threads and thread handles must return to baseline.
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

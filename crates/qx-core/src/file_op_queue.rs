//! Dedicated on-demand file-operation worker queue (docs/architecture.md §3).
//!
//! - Runs all file operations sequentially off the UI thread in one FIFO queue.
//! - Spawns the `"qx-file-ops"` thread on first use and exits after `IDLE_EXIT` without work so
//!   idle thread count stays within the B6 6-thread budget and idle CPU stays strictly 0.
//! - Supports live progress streaming, interactive UI prompts (conflict, read-only, Recycle Bin
//!   pre-check) without blocking other panes, per-operation cancellation, and clean joined shutdown.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use qx_win::{OwnedThread, WinHandle};

use crate::WidePath;
use crate::file_ops::{
    ConflictChoice, ConflictDecision, CreatedDestRecord, FileOpCallbacks, FileOpOptions,
    FileOpPrompt, FileOpReport, NonRecyclableDecision, OpKind, ProgressUpdate, PromptReply,
    ReadOnlyDecision, SkipReason, SkippedItem, alloc_op_id,
    cleanup_unmoved_destination_copies_reporting, copy_items, create_new_folder_cancellable,
    move_items, permanent_delete, recycle_bin_delete, rename_entry_verified_cancellable,
};

/// The file-operation worker thread exits after this long with an empty queue (keeps B6 <= 6).
const IDLE_EXIT: Duration = Duration::from_secs(2);
/// Maximum time `FileOpQueue::drop` waits for an active operation to unwind before detaching a
/// stuck worker thread (matches the bounded-shutdown guarantee of `IoPool` and `ShellThread`).
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

/// Request submitted to `FileOpQueue`.
#[derive(Clone)]
pub enum FileOpRequest {
    Copy {
        items: Vec<(WidePath, Vec<u16>)>,
        dst_dir: WidePath,
    },
    Move {
        items: Vec<(WidePath, Vec<u16>)>,
        dst_dir: WidePath,
    },
    PermanentDelete {
        items: Vec<(WidePath, Vec<u16>)>,
    },
    RecycleBinDelete {
        items: Vec<(WidePath, Vec<u16>)>,
    },
    Rename {
        parent: WidePath,
        old_name: Vec<u16>,
        new_name: Vec<u16>,
    },
    NewFolder {
        parent: WidePath,
        folder_name: Vec<u16>,
    },
    CleanupUnmovedCopies {
        records: Vec<CreatedDestRecord>,
    },
}

impl FileOpRequest {
    pub fn kind(&self) -> OpKind {
        match self {
            Self::Copy { .. } => OpKind::Copy,
            Self::Move { .. } => OpKind::Move,
            Self::PermanentDelete { .. } | Self::CleanupUnmovedCopies { .. } => {
                OpKind::PermanentDelete
            }
            Self::RecycleBinDelete { .. } => OpKind::RecycleBinDelete,
            Self::Rename { .. } => OpKind::Rename,
            Self::NewFolder { .. } => OpKind::NewFolder,
        }
    }
}

/// Interactive prompt delivered to the UI thread with a one-shot reply channel.
pub struct PendingPrompt {
    pub op_id: u64,
    pub prompt: FileOpPrompt,
    reply_tx: Mutex<Option<mpsc::Sender<PromptReply>>>,
}

impl PendingPrompt {
    pub fn reply(&self, answer: PromptReply) {
        if let Some(tx) = self
            .reply_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(answer);
        }
    }
}

/// Events emitted by `FileOpQueue` back to the UI thread.
pub enum FileOpEvent {
    Started {
        op_id: u64,
        kind: OpKind,
        queued_ops: usize,
    },
    Progress(ProgressUpdate),
    Prompt(Arc<PendingPrompt>),
    Completed(Box<FileOpReport>),
}

struct QueuedJob {
    op_id: u64,
    request: FileOpRequest,
    options: FileOpOptions,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct SharedState {
    jobs: VecDeque<QueuedJob>,
    active_cancel: Option<Arc<AtomicBool>>,
    active_prompt: Option<Arc<PendingPrompt>>,
    active_thread: Option<Arc<WinHandle>>,
    stop: bool,
    worker_alive: bool,
}

struct Shared {
    state: Mutex<SharedState>,
    cvar: Condvar,
}

pub type WakeFn = Arc<dyn Fn() + Send + Sync>;
type DoneSignal = Arc<(Mutex<bool>, Condvar)>;

/// Dedicated on-demand single-queue file operation manager.
pub struct FileOpQueue {
    shared: Arc<Shared>,
    tx: mpsc::Sender<FileOpEvent>,
    rx: mpsc::Receiver<FileOpEvent>,
    wake: WakeFn,
    shutdown_timeout: Duration,
    worker: Option<(OwnedThread, DoneSignal)>,
}

impl FileOpQueue {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self::with_shutdown_timeout(wake, DEFAULT_SHUTDOWN_TIMEOUT)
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
        }
    }

    /// Submits a file operation to the FIFO queue, spawning the worker on demand if needed.
    /// Returns `(op_id, cancel_flag)`.
    pub fn submit(
        &mut self,
        request: FileOpRequest,
        options: FileOpOptions,
    ) -> (u64, Arc<AtomicBool>) {
        let op_id = alloc_op_id();
        let cancel = Arc::new(AtomicBool::new(false));
        let need_spawn = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.jobs.push_back(QueuedJob {
                op_id,
                request,
                options,
                cancel: Arc::clone(&cancel),
            });
            let spawn = !st.worker_alive;
            if spawn {
                st.worker_alive = true;
            }
            self.shared.cvar.notify_one();
            spawn
        };

        if need_spawn {
            // Reap any previously exited thread handle cleanly (bounded) before spawning a new one.
            self.join_or_detach_worker();
            let shared = Arc::clone(&self.shared);
            let tx = self.tx.clone();
            let wake = Arc::clone(&self.wake);
            let done = Arc::new((Mutex::new(false), Condvar::new()));
            let done_for_worker = Arc::clone(&done);
            match OwnedThread::spawn("qx-file-ops", move || {
                worker_loop(shared, tx, wake, done_for_worker);
            }) {
                Ok(t) => self.worker = Some((t, done)),
                Err(e) => {
                    log::error!("failed to spawn qx-file-ops worker: {e}");
                    let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.worker_alive = false;
                }
            }
        }
        (op_id, cancel)
    }

    /// Cancels the currently running operation (unblocks any pending prompt and requests
    /// `CancelSynchronousIo` on the worker thread).
    pub fn cancel_current(&self) {
        let (cancel, prompt, thread) = {
            let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.active_cancel.clone(),
                st.active_prompt.clone(),
                st.active_thread.clone(),
            )
        };
        if let Some(c) = cancel {
            c.store(true, Ordering::Release);
        }
        if let Some(p) = prompt {
            p.reply(cancel_reply_for(&p.prompt));
        }
        if let Some(th) = thread {
            let _ = th.cancel_synchronous_io();
        }
    }

    /// Cancels the currently active operation and drops all queued waiting operations.
    pub fn cancel_all(&self) {
        let (cancel, prompt, thread) = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            for j in st.jobs.drain(..) {
                j.cancel.store(true, Ordering::Release);
            }
            (
                st.active_cancel.clone(),
                st.active_prompt.clone(),
                st.active_thread.clone(),
            )
        };
        if let Some(c) = cancel {
            c.store(true, Ordering::Release);
        }
        if let Some(p) = prompt {
            p.reply(cancel_reply_for(&p.prompt));
        }
        if let Some(th) = thread {
            let _ = th.cancel_synchronous_io();
        }
    }

    /// Waits up to `self.shutdown_timeout` for the worker thread to exit, issuing
    /// `CancelSynchronousIo` periodically; detaches the thread if it remains stuck in an
    /// uninterruptible kernel call so UI shutdown never hangs.
    fn join_or_detach_worker(&mut self) {
        let Some((thread, done)) = self.worker.take() else {
            return;
        };
        let deadline = Instant::now() + self.shutdown_timeout;
        let (lock, cvar) = &*done;
        let mut finished = false;
        loop {
            let (prompt, active_thread) = {
                let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                (st.active_prompt.clone(), st.active_thread.clone())
            };
            if let Some(p) = prompt {
                p.reply(cancel_reply_for(&p.prompt));
            }
            if let Some(th) = active_thread {
                let _ = th.cancel_synchronous_io();
            }

            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if *guard {
                finished = true;
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let slice = (deadline - now).min(Duration::from_millis(25));
            let (after, _) = cvar
                .wait_timeout_while(guard, slice, |d| !*d)
                .unwrap_or_else(|e| e.into_inner());
            if *after {
                finished = true;
                break;
            }
        }

        if finished {
            let _ = thread.join();
        } else {
            log::warn!(
                "qx-file-ops worker stayed blocked past {:?} at shutdown; detaching it",
                self.shutdown_timeout
            );
            thread.detach_stuck();
        }
    }

    /// Non-blocking poll for the next event on the UI thread.
    pub fn try_recv(&self) -> Option<FileOpEvent> {
        self.rx.try_recv().ok()
    }

    /// Number of queued waiting operations (excluding the active one).
    pub fn queued_len(&self) -> usize {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .len()
    }
}

impl Drop for FileOpQueue {
    fn drop(&mut self) {
        let (cancel, prompt) = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            for j in st.jobs.drain(..) {
                j.cancel.store(true, Ordering::Release);
            }
            self.shared.cvar.notify_all();
            (st.active_cancel.clone(), st.active_prompt.clone())
        };
        if let Some(c) = cancel {
            c.store(true, Ordering::Release);
        }
        if let Some(p) = prompt {
            p.reply(cancel_reply_for(&p.prompt));
        }
        self.join_or_detach_worker();
    }
}

fn cancel_reply_for(prompt: &FileOpPrompt) -> PromptReply {
    match prompt {
        FileOpPrompt::Conflict { .. } => PromptReply::Conflict(ConflictDecision {
            choice: ConflictChoice::Cancel,
            apply_to_all: false,
        }),
        FileOpPrompt::ReadOnly { .. } => PromptReply::ReadOnly(ReadOnlyDecision {
            clear_readonly: false,
            apply_to_all: false,
            cancel: true,
        }),
        FileOpPrompt::NonRecyclable { .. } => {
            PromptReply::NonRecyclable(NonRecyclableDecision::Cancel)
        }
    }
}

struct QueueCallbacks<'a> {
    op_id: u64,
    shared: &'a Shared,
    tx: &'a mpsc::Sender<FileOpEvent>,
    wake: &'a WakeFn,
    cancel: &'a AtomicBool,
}

impl FileOpCallbacks for QueueCallbacks<'_> {
    fn on_progress(&mut self, mut update: ProgressUpdate) {
        update.queued_ops = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .len();
        let _ = self.tx.send(FileOpEvent::Progress(update));
        (self.wake)();
    }

    fn on_prompt(&mut self, prompt: FileOpPrompt) -> PromptReply {
        if self.cancel.load(Ordering::Acquire) {
            return cancel_reply_for(&prompt);
        }
        let (rtx, rrx) = mpsc::channel();
        let pending = Arc::new(PendingPrompt {
            op_id: self.op_id,
            prompt: prompt.clone(),
            reply_tx: Mutex::new(Some(rtx)),
        });
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.stop {
                return cancel_reply_for(&prompt);
            }
            st.active_prompt = Some(Arc::clone(&pending));
        }
        if self.tx.send(FileOpEvent::Prompt(pending)).is_err() {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active_prompt = None;
            return cancel_reply_for(&prompt);
        }
        (self.wake)();
        let reply = rrx.recv().unwrap_or_else(|_| cancel_reply_for(&prompt));
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active_prompt = None;
        }
        reply
    }
}

fn worker_loop(shared: Arc<Shared>, tx: mpsc::Sender<FileOpEvent>, wake: WakeFn, done: DoneSignal) {
    struct AliveGuard {
        shared: Arc<Shared>,
        done: DoneSignal,
    }
    impl Drop for AliveGuard {
        fn drop(&mut self) {
            {
                let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                st.active_cancel = None;
                st.active_prompt = None;
                st.active_thread = None;
                st.worker_alive = false;
            }
            let (lock, cvar) = &*self.done;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cvar.notify_all();
        }
    }
    let _guard = AliveGuard {
        shared: Arc::clone(&shared),
        done,
    };
    if let Ok(th) = WinHandle::open_current_thread() {
        let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_thread = Some(Arc::new(th));
    }

    loop {
        let (job, remaining_queued) = {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active_cancel = None;
            if st.stop {
                return;
            }
            if st.jobs.is_empty() {
                let (next_st, wait_res) = shared
                    .cvar
                    .wait_timeout_while(st, IDLE_EXIT, |s| !s.stop && s.jobs.is_empty())
                    .unwrap_or_else(|e| e.into_inner());
                st = next_st;
                if st.stop || (st.jobs.is_empty() && wait_res.timed_out()) {
                    st.worker_alive = false;
                    return;
                }
            }
            let Some(job) = st.jobs.pop_front() else {
                continue;
            };
            st.active_cancel = Some(Arc::clone(&job.cancel));
            let rem = st.jobs.len();
            (job, rem)
        };

        let kind = job.request.kind();
        let _ = tx.send(FileOpEvent::Started {
            op_id: job.op_id,
            kind,
            queued_ops: remaining_queued,
        });
        wake();

        let cancel_for_op = Arc::clone(&job.cancel);
        let mut cb = QueueCallbacks {
            op_id: job.op_id,
            shared: &shared,
            tx: &tx,
            wake: &wake,
            cancel: &job.cancel,
        };

        let report = match job.request {
            FileOpRequest::Copy { items, dst_dir } => copy_items(
                job.op_id,
                &items,
                &dst_dir,
                cancel_for_op,
                &job.options,
                &mut cb,
                remaining_queued,
            ),
            FileOpRequest::Move { items, dst_dir } => move_items(
                job.op_id,
                &items,
                &dst_dir,
                cancel_for_op,
                &job.options,
                &mut cb,
                remaining_queued,
            ),
            FileOpRequest::PermanentDelete { items } => permanent_delete(
                job.op_id,
                &items,
                cancel_for_op,
                &job.options,
                &mut cb,
                remaining_queued,
            ),
            FileOpRequest::RecycleBinDelete { items } => recycle_bin_delete(
                job.op_id,
                &items,
                cancel_for_op,
                &job.options,
                &mut cb,
                remaining_queued,
            ),
            FileOpRequest::Rename {
                parent,
                old_name,
                new_name,
            } => {
                let mut rep = FileOpReport {
                    op_id: job.op_id,
                    kind: OpKind::Rename,
                    cancelled: false,
                    succeeded: 0,
                    items_total: 1,
                    skipped: Vec::new(),
                    partial_moves: Vec::new(),
                    failed: Vec::new(),
                    recycle: None,
                    unmoved_created_copies: Vec::new(),
                    dst_display: None,
                };
                if cancel_for_op.load(Ordering::Acquire) {
                    rep.cancelled = true;
                } else {
                    let expected_id = job.options.expected_identities.first().copied().flatten();
                    let missing_required = (job.options.require_identities
                        || !job.options.expected_identities.is_empty())
                        && expected_id.is_none();
                    if missing_required {
                        rep.skipped.push(SkippedItem {
                            path: parent.join_child(&old_name).to_lossy_utf8(),
                            reason: SkipReason::IdentityUnavailable,
                        });
                    } else {
                        match rename_entry_verified_cancellable(
                            &parent,
                            &old_name,
                            &new_name,
                            expected_id,
                            &cancel_for_op,
                        ) {
                            Ok(_) => rep.succeeded = 1,
                            Err(crate::Error::Io { code: 995, .. })
                                if cancel_for_op.load(Ordering::Acquire) =>
                            {
                                rep.cancelled = true;
                            }
                            Err(e) => {
                                if cancel_for_op.load(Ordering::Acquire) {
                                    rep.cancelled = true;
                                } else {
                                    let code = match e {
                                        crate::Error::Io { code, .. } => code,
                                        _ => 87,
                                    };
                                    rep.failed.push(crate::file_ops::FailedItem {
                                        path: parent.join_child(&old_name).to_lossy_utf8(),
                                        op: "rename",
                                        code,
                                    });
                                }
                            }
                        }
                    }
                }
                rep
            }
            FileOpRequest::NewFolder {
                parent,
                folder_name,
            } => {
                let mut rep = FileOpReport {
                    op_id: job.op_id,
                    kind: OpKind::NewFolder,
                    cancelled: false,
                    succeeded: 0,
                    items_total: 1,
                    skipped: Vec::new(),
                    partial_moves: Vec::new(),
                    failed: Vec::new(),
                    recycle: None,
                    unmoved_created_copies: Vec::new(),
                    dst_display: None,
                };
                if cancel_for_op.load(Ordering::Acquire) {
                    rep.cancelled = true;
                } else {
                    match create_new_folder_cancellable(&parent, &folder_name, &cancel_for_op) {
                        Ok(_) => rep.succeeded = 1,
                        Err(crate::Error::Io { code: 995, .. })
                            if cancel_for_op.load(Ordering::Acquire) =>
                        {
                            rep.cancelled = true;
                        }
                        Err(e) => {
                            if cancel_for_op.load(Ordering::Acquire) {
                                rep.cancelled = true;
                            } else {
                                let code = match e {
                                    crate::Error::Io { code, .. } => code,
                                    _ => 87,
                                };
                                rep.failed.push(crate::file_ops::FailedItem {
                                    path: parent.join_child(&folder_name).to_lossy_utf8(),
                                    op: "new_folder",
                                    code,
                                });
                            }
                        }
                    }
                }
                rep
            }
            FileOpRequest::CleanupUnmovedCopies { records } => {
                let total = records.len() as u64;
                let crate::file_ops::CleanupOutcome {
                    removed,
                    failed,
                    cancelled,
                    uncertain,
                } = cleanup_unmoved_destination_copies_reporting(&records, &cancel_for_op);
                let mut rep = FileOpReport {
                    op_id: job.op_id,
                    kind: OpKind::PermanentDelete,
                    cancelled: cancelled || cancel_for_op.load(Ordering::Acquire),
                    succeeded: removed,
                    items_total: total,
                    skipped: Vec::new(),
                    partial_moves: Vec::new(),
                    failed: Vec::new(),
                    recycle: None,
                    unmoved_created_copies: Vec::new(),
                    dst_display: None,
                };
                let kept = failed - uncertain.len() as u64;
                if kept > 0 {
                    rep.failed.push(crate::file_ops::FailedItem {
                        path: format!("{kept} destination copy item(s)"),
                        op: "cleanup_unmoved",
                        code: 5,
                    });
                }
                for path in uncertain {
                    rep.failed.push(crate::file_ops::FailedItem {
                        path,
                        op: crate::file_ops::CLEANUP_UNCERTAIN_OP,
                        code: 5,
                    });
                }
                rep
            }
        };

        if tx.send(FileOpEvent::Completed(Box::new(report))).is_err() {
            return;
        }
        wake();
    }
}

//! IOCP-backed directory change watcher with decoupled directory opens, 100 ms debounce,
//! guaranteed pinning/cleanup, and bounded shutdown (docs/architecture.md §2.4).
//!
//! Architecture:
//! - The single completion-loop thread (`qx-watcher`) owns `WatchPort` (IOCP + all pinned
//!   `OVERLAPPED`/64 KiB slots) and NEVER calls `CreateFileW` synchronously, so a slow or stalled
//!   open (such as a local junction pointing to an unavailable SMB share) can never block other
//!   watches or hang `Shutdown`.
//! - Callers either open the overlapped handle on `IoPool` and attach it via `WatchRegistrar`
//!   (arming `ReadDirectoryChangesW` BEFORE baseline enumeration starts, with zero extra threads),
//!   or call `Watcher::watch()` which opens on a lazy, cancellable opener thread.
//! - Dropping `Watch` sends `Close(id)` and wakes the IOCP; nothing is freed on the UI thread.
//! - Dropping `Watcher` cancels all watches and waits up to `WATCHER_SHUTDOWN_TIMEOUT` (250 ms),
//!   detaching only if a kernel call refuses to unwind while `WatchPort` retains ownership of any
//!   pending buffers.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use qx_win::fs::open_directory_for_watch;
use qx_win::text::equals_ignore_case;
use qx_win::watch::{WAKE_COMPLETION_KEY, WatchPort, WatchPortEvent, WatchWaker};
use qx_win::{OwnedThread, WinHandle};

#[cfg(any(test, feature = "test-hooks"))]
use qx_win::WinError;

use crate::{Error, WidePath};

/// Coalescing window after the first change notification for a watched directory (§2.4).
pub const WATCH_DEBOUNCE: Duration = Duration::from_millis(100);

/// Above this many unique changed names in one debounce window, trigger full re-enumeration (§2.4).
pub const WATCH_MAX_DELTA_NAMES: usize = 500;

/// Maximum time `Watcher::drop` waits for threads stuck in an uninterruptible kernel call before
/// detaching so app exit never hangs (matching `IoPool::SHUTDOWN_TIMEOUT`).
const WATCHER_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(250);

/// Optional test hook intercepting watch directory opens (`#[cfg(any(test, feature = "test-hooks"))]`).
#[cfg(any(test, feature = "test-hooks"))]
pub type WatchOpenHook =
    Arc<dyn Fn(&WidePath) -> Option<Result<WinHandle, WinError>> + Send + Sync>;

/// Events delivered from the watcher thread to the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    /// Specific filenames changed within the watched directory; stat them on `IoPool`.
    Delta {
        pane_id: usize,
        generation: u64,
        names: Vec<Vec<u16>>,
    },
    /// Buffer overflowed (`ERROR_NOTIFY_ENUM_DIR` / 0 bytes) or > 500 names changed -> re-enumerate.
    FullRefresh { pane_id: usize, generation: u64 },
}

type AttachWaitState = Arc<(Mutex<Option<bool>>, Condvar)>;

/// Ensures synchronous attach waiters always unblock even if `qx-watcher` exits before processing.
struct AttachAck {
    state: AttachWaitState,
    resolved: bool,
}

impl AttachAck {
    fn new() -> (Self, AttachWaitState) {
        let state = Arc::new((Mutex::new(None), Condvar::new()));
        (
            Self {
                state: Arc::clone(&state),
                resolved: false,
            },
            state,
        )
    }

    fn resolve(mut self, ok: bool) {
        self.resolved = true;
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(ok);
        cvar.notify_all();
    }
}

impl Drop for AttachAck {
    fn drop(&mut self) {
        if !self.resolved {
            let (lock, cvar) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(false);
                cvar.notify_all();
            }
        }
    }
}

enum WatchCmd {
    Attach {
        id: usize,
        pane_id: usize,
        generation: u64,
        dir_handle: WinHandle,
        /// Checked on the watcher thread BEFORE arming so a `Close(id)` arriving before `Attach`
        /// (after `Watch` dropped) can never leave an ownerless watch armed until shutdown.
        cancelled: Option<Arc<AtomicBool>>,
        ack: Option<AttachAck>,
    },
    Close(usize),
    Shutdown,
}

/// Handle held by a visible pane for its active folder watch.
///
/// Dropping `Watch` enqueues `Close(id)` and wakes the watcher thread; no OS handles or buffers
/// are touched on the UI thread.
pub struct Watch {
    id: usize,
    cancelled: Arc<AtomicBool>,
    cmd_tx: mpsc::Sender<WatchCmd>,
    waker: WatchWaker,
}

impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watch").field("id", &self.id).finish()
    }
}

impl Watch {
    pub fn id(&self) -> usize {
        self.id
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(WatchCmd::Close(self.id));
        self.waker.wake();
    }
}

/// Cloneable registrar allowing `IoPool` workers to attach already-opened directory handles to the
/// IOCP completion loop and wait until `ReadDirectoryChangesW` is armed BEFORE enumerating.
#[derive(Clone)]
pub struct WatchRegistrar {
    cmd_tx: mpsc::Sender<WatchCmd>,
    waker: WatchWaker,
    next_id: Arc<AtomicUsize>,
}

impl WatchRegistrar {
    fn alloc_id(&self) -> usize {
        let mut id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if id == WAKE_COMPLETION_KEY {
            id = self.next_id.fetch_add(1, Ordering::Relaxed);
        }
        id
    }

    /// Attaches an already-opened overlapped `dir_handle` to `qx-watcher` and blocks briefly until
    /// `ReadDirectoryChangesW` is armed on the IOCP.
    ///
    /// Never blocks on disk/network I/O because `qx-watcher` never calls `CreateFileW`.
    pub fn attach_opened_handle(
        &self,
        pane_id: usize,
        generation: u64,
        dir_handle: WinHandle,
    ) -> Option<Watch> {
        let id = self.alloc_id();
        let (ack, wait_state) = AttachAck::new();
        if self
            .cmd_tx
            .send(WatchCmd::Attach {
                id,
                pane_id,
                generation,
                dir_handle,
                cancelled: None,
                ack: Some(ack),
            })
            .is_err()
        {
            return None;
        }
        self.waker.wake();

        let (lock, cvar) = &*wait_state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        if *guard == Some(true) {
            Some(Watch {
                id,
                cancelled: Arc::new(AtomicBool::new(false)),
                cmd_tx: self.cmd_tx.clone(),
                waker: self.waker.clone(),
            })
        } else {
            None
        }
    }
}

struct OpenRequest {
    id: usize,
    pane_id: usize,
    generation: u64,
    path: WidePath,
    cancelled: Arc<AtomicBool>,
}

struct OpenerQueueInner {
    pending: VecDeque<OpenRequest>,
    active_thread: Option<Arc<WinHandle>>,
    shutdown: bool,
}

struct OpenerState {
    queue: Mutex<OpenerQueueInner>,
    wake: Condvar,
    done: (Mutex<bool>, Condvar),
}

struct TrackedMeta {
    pane_id: usize,
    generation: u64,
    pending_names: Vec<Vec<u16>>,
    overflow: bool,
    debounce_deadline: Option<Instant>,
}

impl TrackedMeta {
    fn record_names(&mut self, names: Vec<Vec<u16>>, now: Instant) {
        if self.debounce_deadline.is_none() {
            self.debounce_deadline = Some(now + WATCH_DEBOUNCE);
        }
        if self.overflow {
            return;
        }
        for name in names {
            if let Some(existing) = self
                .pending_names
                .iter_mut()
                .find(|existing| equals_ignore_case(existing, &name))
            {
                // Preserve the newest spelling (e.g. `FILE_ACTION_RENAMED_NEW_NAME` after
                // `FILE_ACTION_RENAMED_OLD_NAME` on a case-only rename `Report.txt` -> `REPORT.txt`).
                *existing = name;
                continue;
            }
            if self.pending_names.len() >= WATCH_MAX_DELTA_NAMES {
                self.overflow = true;
                self.pending_names.clear();
                return;
            }
            self.pending_names.push(name);
        }
    }

    fn record_overflow(&mut self, now: Instant) {
        if self.debounce_deadline.is_none() {
            self.debounce_deadline = Some(now + WATCH_DEBOUNCE);
        }
        self.overflow = true;
        self.pending_names.clear();
    }

    fn take_ready_event(&mut self, now: Instant) -> Option<WatchEvent> {
        let deadline = self.debounce_deadline?;
        if now < deadline {
            return None;
        }
        self.debounce_deadline = None;
        if self.overflow {
            self.overflow = false;
            self.pending_names.clear();
            Some(WatchEvent::FullRefresh {
                pane_id: self.pane_id,
                generation: self.generation,
            })
        } else {
            let names = std::mem::take(&mut self.pending_names);
            if names.is_empty() {
                None
            } else {
                Some(WatchEvent::Delta {
                    pane_id: self.pane_id,
                    generation: self.generation,
                    names,
                })
            }
        }
    }
}

/// Single-threaded IOCP change-watcher service with bounded shutdown and off-loop directory opens.
pub struct Watcher {
    cmd_tx: mpsc::Sender<WatchCmd>,
    event_rx: mpsc::Receiver<WatchEvent>,
    waker: WatchWaker,
    next_id: Arc<AtomicUsize>,
    loop_done: Arc<(Mutex<bool>, Condvar)>,
    loop_thread: Option<OwnedThread<()>>,
    /// Lazily started ONLY if `Watcher::watch()` is called directly (not used by `WatchRegistrar`).
    opener: Mutex<Option<(Arc<OpenerState>, OwnedThread<()>)>>,
    #[cfg(any(test, feature = "test-hooks"))]
    open_hook: Option<WatchOpenHook>,
    #[cfg(test)]
    before_attach_send: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Watcher {
    /// Starts the IOCP watcher completion-loop thread (zero blocking opens on this thread).
    pub fn new(notify_ui: impl Fn() + Send + Sync + 'static) -> Result<Self, Error> {
        Self::build(
            Arc::new(notify_ui),
            #[cfg(any(test, feature = "test-hooks"))]
            None,
            #[cfg(test)]
            None,
        )
    }

    /// Starts a `Watcher` with a test hook intercepting standalone `watch()` directory opens.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn with_open_hook(
        notify_ui: impl Fn() + Send + Sync + 'static,
        open_hook: WatchOpenHook,
    ) -> Result<Self, Error> {
        Self::build(
            Arc::new(notify_ui),
            Some(open_hook),
            #[cfg(test)]
            None,
        )
    }

    fn build(
        notify_ui: Arc<dyn Fn() + Send + Sync>,
        #[cfg(any(test, feature = "test-hooks"))] open_hook: Option<WatchOpenHook>,
        #[cfg(test)] before_attach_send: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, Error> {
        let port = WatchPort::new().map_err(|e| Error::io("create_iocp", "watcher", e.code()))?;
        let waker = port.waker();
        let (cmd_tx, cmd_rx) = mpsc::channel::<WatchCmd>();
        let (event_tx, event_rx) = mpsc::channel::<WatchEvent>();
        let loop_done = Arc::new((Mutex::new(false), Condvar::new()));
        let loop_done_w = Arc::clone(&loop_done);

        let loop_thread = OwnedThread::spawn("qx-watcher", move || {
            watcher_loop(port, cmd_rx, event_tx, notify_ui);
            let (lock, cvar) = &*loop_done_w;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            *finished = true;
            cvar.notify_all();
        })
        .map_err(|e| {
            Error::io(
                "spawn_watcher",
                "qx-watcher",
                e.raw_os_error().unwrap_or(1) as u32,
            )
        })?;

        Ok(Self {
            cmd_tx,
            event_rx,
            waker,
            next_id: Arc::new(AtomicUsize::new(1)),
            loop_done,
            loop_thread: Some(loop_thread),
            opener: Mutex::new(None),
            #[cfg(any(test, feature = "test-hooks"))]
            open_hook,
            #[cfg(test)]
            before_attach_send,
        })
    }

    /// Returns a cloneable `WatchRegistrar` for attaching already-opened handles from `IoPool`.
    pub fn registrar(&self) -> WatchRegistrar {
        WatchRegistrar {
            cmd_tx: self.cmd_tx.clone(),
            waker: self.waker.clone(),
            next_id: Arc::clone(&self.next_id),
        }
    }

    /// Asynchronously opens `path` on the decoupled opener thread (never blocking the IOCP loop)
    /// and attaches it once open. Returns an RAII `Watch` handle immediately.
    pub fn watch(&self, pane_id: usize, generation: u64, path: WidePath) -> Watch {
        let id = self.registrar().alloc_id();
        let cancelled = Arc::new(AtomicBool::new(false));
        let req = OpenRequest {
            id,
            pane_id,
            generation,
            path,
            cancelled: Arc::clone(&cancelled),
        };

        let opener_state = self.ensure_opener_started();
        if let Some(state) = opener_state {
            let mut guard = state.queue.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.shutdown {
                guard.pending.push_back(req);
                state.wake.notify_one();
            }
        }

        Watch {
            id,
            cancelled,
            cmd_tx: self.cmd_tx.clone(),
            waker: self.waker.clone(),
        }
    }

    fn ensure_opener_started(&self) -> Option<Arc<OpenerState>> {
        let mut guard = self.opener.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ref state, _)) = *guard {
            return Some(Arc::clone(state));
        }
        let state = Arc::new(OpenerState {
            queue: Mutex::new(OpenerQueueInner {
                pending: VecDeque::new(),
                active_thread: None,
                shutdown: false,
            }),
            wake: Condvar::new(),
            done: (Mutex::new(false), Condvar::new()),
        });
        let state_w = Arc::clone(&state);
        let cmd_tx = self.cmd_tx.clone();
        let waker = self.waker.clone();
        #[cfg(any(test, feature = "test-hooks"))]
        let open_hook = self.open_hook.clone();
        #[cfg(test)]
        let before_attach_send = self.before_attach_send.clone();

        match OwnedThread::spawn("qx-watch-open", move || {
            opener_loop(
                &state_w,
                &cmd_tx,
                &waker,
                #[cfg(any(test, feature = "test-hooks"))]
                open_hook.as_ref(),
                #[cfg(test)]
                before_attach_send.as_ref(),
            );
            let (lock, cvar) = &state_w.done;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            *finished = true;
            cvar.notify_all();
        }) {
            Ok(thread) => {
                *guard = Some((Arc::clone(&state), thread));
                Some(state)
            }
            Err(err) => {
                log::warn!("failed to spawn watch opener thread: {err}");
                None
            }
        }
    }

    /// Non-blocking drain of pending `WatchEvent`s (called from the UI thread).
    pub fn try_recv(&self) -> Option<WatchEvent> {
        self.event_rx.try_recv().ok()
    }

    /// Blocking receive with timeout (for tests).
    pub fn recv_timeout(&self, timeout: Duration) -> Option<WatchEvent> {
        self.event_rx.recv_timeout(timeout).ok()
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let deadline = Instant::now() + WATCHER_SHUTDOWN_TIMEOUT;

        // 1. Stop any lazily-spawned opener thread first (bounded wait + CancelSynchronousIo).
        let opener = self.opener.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((state, thread)) = opener {
            let active_handle = {
                let mut q = state.queue.lock().unwrap_or_else(|e| e.into_inner());
                q.shutdown = true;
                for req in q.pending.drain(..) {
                    req.cancelled.store(true, Ordering::Release);
                }
                q.active_thread.clone()
            };
            state.wake.notify_all();
            if let Some(ref h) = active_handle {
                let _ = h.cancel_synchronous_io();
            }

            let (lock, cvar) = &state.done;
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
                if !*finished && let Some(ref h) = active_handle {
                    let _ = h.cancel_synchronous_io();
                }
            }
            let is_done = *finished;
            drop(finished);
            if is_done {
                let _ = thread.join();
            } else {
                log::warn!("detaching watch opener thread still blocked during shutdown");
                thread.detach_stuck();
            }
        }

        // 2. Signal the IOCP completion loop to cancel all slots and drain final packets.
        let _ = self.cmd_tx.send(WatchCmd::Shutdown);
        self.waker.wake();

        // 3. Bounded wait on the completion loop: join cleanly if done within deadline, otherwise
        //    detach while the watcher thread keeps exclusive ownership of `WatchPort` and all
        //    pending `OVERLAPPED` / buffer allocations.
        let (lock, cvar) = &*self.loop_done;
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
        }
        let is_done = *finished;
        drop(finished);
        if let Some(thread) = self.loop_thread.take() {
            if is_done {
                let _ = thread.join();
            } else {
                log::warn!("detaching watcher thread still draining IOCP during shutdown");
                thread.detach_stuck();
            }
        }
    }
}

fn opener_loop(
    state: &OpenerState,
    cmd_tx: &mpsc::Sender<WatchCmd>,
    waker: &WatchWaker,
    #[cfg(any(test, feature = "test-hooks"))] open_hook: Option<&WatchOpenHook>,
    #[cfg(test)] before_attach_send: Option<&Arc<dyn Fn() + Send + Sync>>,
) {
    let self_thread = WinHandle::open_current_thread().ok().map(Arc::new);
    loop {
        let req = {
            let mut q = state.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.active_thread = None;
            loop {
                if q.shutdown {
                    return;
                }
                if let Some(r) = q.pending.pop_front() {
                    if r.cancelled.load(Ordering::Acquire) {
                        continue;
                    }
                    q.active_thread = self_thread.clone();
                    break r;
                }
                q = state.wake.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };

        let open_res = {
            #[cfg(any(test, feature = "test-hooks"))]
            let hooked = open_hook.and_then(|h| h(&req.path));
            #[cfg(not(any(test, feature = "test-hooks")))]
            let hooked: Option<Result<WinHandle, qx_win::WinError>> = None;

            match hooked {
                Some(r) => r,
                None => match req.path.extended_cstr() {
                    Ok(ext) => open_directory_for_watch(&ext),
                    Err(_) => continue,
                },
            }
        };

        // Clear active thread handle before attaching or exiting.
        let shutting_down = {
            let mut q = state.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.active_thread = None;
            q.shutdown
        };

        if shutting_down || req.cancelled.load(Ordering::Acquire) {
            continue;
        }

        #[cfg(test)]
        if let Some(hook) = before_attach_send {
            hook();
        }

        if let Ok(dir_handle) = open_res {
            let _ = cmd_tx.send(WatchCmd::Attach {
                id: req.id,
                pane_id: req.pane_id,
                generation: req.generation,
                dir_handle,
                cancelled: Some(req.cancelled),
                ack: None,
            });
            waker.wake();
        }
    }
}

fn watcher_loop(
    mut port: WatchPort,
    cmd_rx: mpsc::Receiver<WatchCmd>,
    event_tx: mpsc::Sender<WatchEvent>,
    notify_ui: Arc<dyn Fn() + Send + Sync>,
) {
    let mut meta: HashMap<usize, TrackedMeta> = HashMap::new();
    let mut shutting_down = false;

    loop {
        // 1. Drain any pending commands (Attach / Close / Shutdown).
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                WatchCmd::Attach {
                    id,
                    pane_id,
                    generation,
                    dir_handle,
                    cancelled,
                    ack,
                } => {
                    if shutting_down
                        || cancelled
                            .as_ref()
                            .is_some_and(|c| c.load(Ordering::Acquire))
                    {
                        if let Some(a) = ack {
                            a.resolve(false);
                        }
                        continue;
                    }
                    match port.add_watch(id, dir_handle) {
                        Ok(()) => {
                            meta.insert(
                                id,
                                TrackedMeta {
                                    pane_id,
                                    generation,
                                    pending_names: Vec::new(),
                                    overflow: false,
                                    debounce_deadline: None,
                                },
                            );
                            if let Some(a) = ack {
                                a.resolve(true);
                            }
                        }
                        Err(err) => {
                            log::debug!("watch attach/arm failed for id {id}: {err}");
                            if let Some(a) = ack {
                                a.resolve(false);
                            }
                        }
                    }
                }
                WatchCmd::Close(id) => {
                    meta.remove(&id);
                    port.begin_close(id);
                }
                WatchCmd::Shutdown => {
                    shutting_down = true;
                    meta.clear();
                    port.begin_close_all();
                }
            }
        }

        // 2. If shutting down and all closing slots have dequeued their final packet, exit cleanly.
        if shutting_down && port.slot_count() == 0 {
            return;
        }

        // 3. Flush any debounced events whose 100 ms window has elapsed.
        let now = Instant::now();
        let mut next_timeout_ms = u32::MAX; // INFINITE -> 0% idle CPU!
        if !shutting_down {
            for tracked in meta.values_mut() {
                if let Some(ev) = tracked.take_ready_event(now)
                    && event_tx.send(ev).is_ok()
                {
                    notify_ui();
                }
                if let Some(deadline) = tracked.debounce_deadline {
                    let rem = deadline
                        .saturating_duration_since(now)
                        .as_millis()
                        .clamp(1, u32::MAX as u128) as u32;
                    next_timeout_ms = next_timeout_ms.min(rem);
                }
            }
        } else {
            next_timeout_ms = 500;
        }

        // 4. Poll IOCP, consuming each dequeued packet once inside `WatchPort`.
        let poll_res = port.poll_completions(next_timeout_ms, |ev| {
            let pkt_now = Instant::now();
            match ev {
                WatchPortEvent::Closed { id } => {
                    meta.remove(&id);
                }
                WatchPortEvent::Changes { id, names } => {
                    if !shutting_down && let Some(tracked) = meta.get_mut(&id) {
                        tracked.record_names(names, pkt_now);
                    }
                }
                WatchPortEvent::Overflow { id } => {
                    if !shutting_down && let Some(tracked) = meta.get_mut(&id) {
                        tracked.record_overflow(pkt_now);
                    }
                }
                WatchPortEvent::Error { id, status } => {
                    log::debug!("watch slot {id} stopped with status 0x{status:08X}");
                    meta.remove(&id);
                }
            }
        });
        if let Err(err) = poll_res {
            log::warn!("IOCP poll error in watcher: {err}");
            if shutting_down && port.slot_count() == 0 {
                return;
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

    fn lock_counters() -> std::sync::MutexGuard<'static, ()> {
        crate::TEST_COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    struct TempDir(PathBuf);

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
    fn watcher_detects_add_rename_case_only_rename_and_delete_with_debounce() {
        let _lock = lock_counters();
        let before = qx_win::LiveCounters::snapshot();
        let dir = TempDir::create("qx-watch-events");
        let path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();

        {
            let watcher = Watcher::new(|| {}).unwrap();
            // Arm synchronously via `WatchRegistrar` (zero sleep needed!).
            let ext = path.extended_cstr().unwrap();
            let dir_h = open_directory_for_watch(&ext).unwrap();
            let _w = watcher
                .registrar()
                .attach_opened_handle(1, 7, dir_h)
                .unwrap();

            let f1 = dir.0.join("Report.txt");
            let f2 = dir.0.join("REPORT.txt");
            let _ = std::fs::File::create_new(&f1).unwrap();
            std::fs::rename(&f1, &f2).unwrap();

            let mut saw_upper = false;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if let Some(WatchEvent::Delta {
                    pane_id: 1,
                    generation: 7,
                    names,
                }) = watcher.recv_timeout(Duration::from_millis(200))
                    && names
                        .iter()
                        .any(|n| String::from_utf16_lossy(n) == "REPORT.txt")
                {
                    saw_upper = true;
                    break;
                }
            }
            assert!(
                saw_upper,
                "case-only rename Report.txt -> REPORT.txt must preserve exact newest spelling"
            );

            std::fs::remove_file(&f2).unwrap();
            let mut saw_del = false;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if let Some(WatchEvent::Delta {
                    pane_id: 1,
                    generation: 7,
                    names,
                }) = watcher.recv_timeout(Duration::from_millis(200))
                    && names
                        .iter()
                        .any(|n| String::from_utf16_lossy(n) == "REPORT.txt")
                {
                    saw_del = true;
                    break;
                }
            }
            assert!(saw_del);
        }

        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.watch_slots, before.watch_slots);
        assert_eq!(after.watch_pending_reads, before.watch_pending_reads);
        assert_eq!(after.handles(), before.handles());
        assert_eq!(after.threads, before.threads);
    }

    /// Fix 2 test: a stalled watch open (e.g. a local-letter junction pointing to an unavailable
    /// share) must NOT block the completion-loop thread for healthy watches AND must NOT hang
    /// `Watcher::drop` past bounded shutdown.
    #[test]
    fn stalled_watch_open_does_not_block_other_watches_or_hang_shutdown() {
        let _lock = lock_counters();
        let before = qx_win::LiveCounters::snapshot();
        let healthy_dir = TempDir::create("qx-watch-healthy");
        let healthy_path = WidePath::from_os_str(healthy_dir.0.as_os_str()).unwrap();
        let stalled_local_junction =
            WidePath::from_str_path("C:\\qx-simulated-junction-to-dead-share").unwrap();

        let entered_stall = Arc::new(Barrier::new(2));
        let entered_stall_h = Arc::clone(&entered_stall);
        let release_stall = Arc::new((Mutex::new(false), Condvar::new()));
        let release_stall_h = Arc::clone(&release_stall);
        let stalled_match = stalled_local_junction.clone();

        let hook: WatchOpenHook = Arc::new(move |p| {
            if *p == stalled_match {
                entered_stall_h.wait();
                let (lock, cvar) = &*release_stall_h;
                let mut done = lock.lock().unwrap();
                while !*done {
                    done = cvar.wait(done).unwrap();
                }
                return Some(Err(WinError(995)));
            }
            None
        });

        {
            let watcher = Watcher::with_open_hook(|| {}, hook).unwrap();

            // Arm a healthy watch synchronously via `WatchRegistrar`.
            let ext = healthy_path.extended_cstr().unwrap();
            let dir_h = open_directory_for_watch(&ext).unwrap();
            let _healthy_w = watcher
                .registrar()
                .attach_opened_handle(1, 1, dir_h)
                .unwrap();

            // Trigger a stalled watch open on the opener thread.
            let _stalled_w = watcher.watch(2, 2, stalled_local_junction);
            entered_stall.wait();

            // Healthy watch MUST continue delivering live events immediately while opener is stalled!
            let _ = std::fs::File::create_new(healthy_dir.0.join("still_alive.txt")).unwrap();
            let ev = watcher.recv_timeout(Duration::from_secs(2)).unwrap();
            match ev {
                WatchEvent::Delta {
                    pane_id: 1,
                    generation: 1,
                    names,
                } => assert!(
                    names
                        .iter()
                        .any(|n| String::from_utf16_lossy(n) == "still_alive.txt")
                ),
                other => panic!("expected healthy Delta while opener stalled, got {other:?}"),
            }

            // Dropping `Watcher` while opener is uninterruptibly stalled must finish in bounded time!
            let t0 = Instant::now();
            let watchdog = qx_win::test_watchdog::Watchdog::arm(
                "Watcher::drop with a stalled open",
                Duration::from_secs(5),
            );
            drop(_healthy_w);
            drop(_stalled_w);
            drop(watcher);
            watchdog.disarm();
            let elapsed = t0.elapsed();
            assert!(
                elapsed < Duration::from_secs(1),
                "Watcher::drop hung on stalled open: {elapsed:?}"
            );
        }

        // Release detached test thread so debug counters return cleanly.
        {
            let (lock, cvar) = &*release_stall;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let now = qx_win::LiveCounters::snapshot();
            if now.threads == before.threads && now.handles() == before.handles() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.watch_slots, before.watch_slots);
        assert_eq!(after.watch_pending_reads, before.watch_pending_reads);
        assert_eq!(after.handles(), before.handles());
        assert_eq!(after.threads, before.threads);
    }

    /// Fix 4 (round 2): Forces `Watch::drop` (sending `Close(id)`) to arrive and be processed by
    /// `qx-watcher` strictly AFTER `opener_loop` passed its pre-send cancel check and BEFORE
    /// `Attach` is sent, proving `Attach` checks `cancelled` on the watcher thread and never arms
    /// an ownerless watch slot (zero sleeps).
    #[test]
    fn close_arriving_before_attach_never_arms_ownerless_watch() {
        let _lock = lock_counters();
        let before = qx_win::LiveCounters::snapshot();
        let dir = TempDir::create("qx-close-before-attach");
        let path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();
        let ext = path.extended_cstr().unwrap();

        let arrived1 = Arc::new(Barrier::new(2));
        let resume1 = Arc::new(Barrier::new(2));
        let arrived2 = Arc::new(Barrier::new(2));
        let arrived1_h = Arc::clone(&arrived1);
        let resume1_h = Arc::clone(&resume1);
        let arrived2_h = Arc::clone(&arrived2);
        let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let call_count_h = Arc::clone(&call_count);

        {
            let watcher = Watcher::build(
                Arc::new(|| {}),
                None,
                Some(Arc::new(move || {
                    match call_count_h.fetch_add(1, Ordering::AcqRel) {
                        0 => {
                            arrived1_h.wait();
                            resume1_h.wait();
                        }
                        1 => {
                            arrived2_h.wait();
                        }
                        _ => {}
                    }
                })),
            )
            .unwrap();

            // 1. Start async open; pause opener AFTER `req.cancelled` check and BEFORE `Attach` send.
            let w = watcher.watch(1, 1, path.clone());
            arrived1.wait();

            // 2. Drop `Watch` now: sets `cancelled = true` and sends `WatchCmd::Close(1)` FIRST!
            drop(w);

            // 3. Flush `qx-watcher` deterministically (no sleep!) via a synchronous registrar attach
            //    + drop so `Close(1)` is guaranteed processed BEFORE `Attach(1)` is even sent.
            {
                let probe_h = open_directory_for_watch(&ext).unwrap();
                let probe = watcher
                    .registrar()
                    .attach_opened_handle(99, 1, probe_h)
                    .unwrap();
                drop(probe);
            }

            // 4. Release opener so the late `Attach(1)` is sent AFTER `Close(1)` already ran,
            //    then enqueue a second watch and wait for `opener_loop` (single-threaded FIFO) to
            //    reach its hook — proving `Attach(1)` has already been sent on `cmd_tx`!
            resume1.wait();
            let w2 = watcher.watch(2, 1, path.clone());
            arrived2.wait();

            // 5. Drop `w2` and flush `qx-watcher` synchronously via registrar probes so `Attach(1)`
            //    is guaranteed processed while `watcher` is still alive. Only `probe3` may remain
            //    armed (`watch_slots == before + 1`).
            drop(w2);
            {
                let probe_h = open_directory_for_watch(&ext).unwrap();
                let probe = watcher
                    .registrar()
                    .attach_opened_handle(99, 2, probe_h)
                    .unwrap();
                drop(probe);
            }
            let probe_h3 = open_directory_for_watch(&ext).unwrap();
            let probe3 = watcher
                .registrar()
                .attach_opened_handle(99, 3, probe_h3)
                .unwrap();
            #[cfg(debug_assertions)]
            {
                let mid = qx_win::LiveCounters::snapshot();
                assert_eq!(
                    mid.watch_slots,
                    before.watch_slots + 1,
                    "late Attach after Close armed an ownerless watch slot! mid={mid:?}, before={before:?}"
                );
            }
            drop(probe3);
        }

        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.watch_slots, before.watch_slots);
        assert_eq!(after.watch_pending_reads, before.watch_pending_reads);
        assert_eq!(after.handles(), before.handles());
        assert_eq!(after.threads, before.threads);
    }

    /// §2.4 acceptance test: opens and closes 1,000 watches under concurrent file churn.
    #[test]
    fn open_close_1000_watches_under_concurrent_file_churn_returns_to_baseline() {
        let _lock = lock_counters();
        let dir = TempDir::create("qx-watch-1000");
        let path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();
        let ext = path.extended_cstr().unwrap();

        // Warm up once before capturing OS handle baseline.
        {
            let w = Watcher::new(|| {}).unwrap();
            let h = open_directory_for_watch(&ext).unwrap();
            let _watch = w.registrar().attach_opened_handle(0, 1, h).unwrap();
        }

        let before = qx_win::LiveCounters::snapshot();
        let handles_before = qx_win::metrics::current_process_handle_count().unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let dir_bg = dir.0.clone();
        let churn_thread = OwnedThread::spawn("qx-watch-churn", move || {
            let mut seq = 0u64;
            while !stop_bg.load(Ordering::Acquire) {
                let a = dir_bg.join(format!("churn_{seq}.tmp"));
                let b = dir_bg.join(format!("churn_{seq}_ren.tmp"));
                if std::fs::File::create(&a).is_ok() {
                    let _ = std::fs::rename(&a, &b);
                    let _ = std::fs::remove_file(&b);
                }
                seq = seq.wrapping_add(1);
            }
        })
        .unwrap();

        {
            let watcher = Watcher::new(|| {}).unwrap();
            let reg = watcher.registrar();
            for i in 0..1_000u64 {
                let dir_h = open_directory_for_watch(&ext).unwrap();
                let w = reg
                    .attach_opened_handle((i % 4) as usize, i + 1, dir_h)
                    .unwrap();
                if i % 50 == 0 {
                    std::thread::sleep(Duration::from_millis(2));
                }
                drop(w);
                while watcher.try_recv().is_some() {}
            }
        }

        stop.store(true, Ordering::Release);
        churn_thread.join().unwrap();

        let after = qx_win::LiveCounters::snapshot();
        let handles_after = qx_win::metrics::current_process_handle_count().unwrap();
        assert_eq!(after.watch_slots, before.watch_slots);
        assert_eq!(after.watch_pending_reads, before.watch_pending_reads);
        assert_eq!(after.handles(), before.handles());
        assert_eq!(after.threads, before.threads);
        assert!(
            handles_after <= handles_before + 4,
            "OS handle count grew after 1,000 watch open/close cycles: before={handles_before}, after={handles_after}"
        );
    }
}

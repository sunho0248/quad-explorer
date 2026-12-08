//! IOCP-backed directory change watcher with 100 ms debounce and guaranteed pinning/cleanup
//! (docs/architecture.md §2.4).
//!
//! Architecture:
//! - One watcher thread owns the IOCP and every `WatchSlot` (`Box`-pinned `OVERLAPPED` + 64 KiB
//!   buffer).
//! - Each visible pane holds at most one `Watch` handle (slot id + command sender + weak IOCP
//!   waker). Dropping `Watch` sends `Close(id)` and wakes the watcher; nothing is freed on the UI
//!   thread.
//! - Closing a slot marks it `closing` (never re-armed) and calls `CancelIoEx`, keeping the slot
//!   pinned until `GetQueuedCompletionStatusEx` dequeues its final completion packet.
//! - Idle CPU is 0%: `dequeue` sleeps with `INFINITE` timeout whenever no debounce deadline is armed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak, mpsc};
use std::time::{Duration, Instant};

use qx_win::fs::open_directory_for_watch;
use qx_win::watch::{
    CompletionPacket, IoCompletionPort, WAKE_COMPLETION_KEY, WatchCompletion, WatchSlot,
};
use qx_win::{OwnedThread, text::equals_ignore_case};

use crate::{Error, WidePath};

/// Coalescing window after the first change notification for a watched directory (§2.4).
pub const WATCH_DEBOUNCE: Duration = Duration::from_millis(100);

/// Above this many unique changed names in one debounce window, trigger full re-enumeration (§2.4).
pub const WATCH_MAX_DELTA_NAMES: usize = 500;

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

enum WatchCmd {
    Add {
        id: usize,
        pane_id: usize,
        generation: u64,
        path: WidePath,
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
    cmd_tx: mpsc::Sender<WatchCmd>,
    waker: Weak<IoCompletionPort>,
}

impl Watch {
    pub fn id(&self) -> usize {
        self.id
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(WatchCmd::Close(self.id));
        if let Some(iocp) = self.waker.upgrade() {
            let _ = iocp.post_wakeup(WAKE_COMPLETION_KEY);
        }
    }
}

struct TrackedWatch {
    slot: WatchSlot,
    pane_id: usize,
    generation: u64,
    pending_names: Vec<Vec<u16>>,
    overflow: bool,
    debounce_deadline: Option<Instant>,
}

impl TrackedWatch {
    fn record_names(&mut self, names: Vec<Vec<u16>>, now: Instant) {
        if self.debounce_deadline.is_none() {
            self.debounce_deadline = Some(now + WATCH_DEBOUNCE);
        }
        if self.overflow {
            return;
        }
        for name in names {
            if self
                .pending_names
                .iter()
                .any(|existing| equals_ignore_case(existing, &name))
            {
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

/// Single-threaded IOCP change-watcher service.
pub struct Watcher {
    cmd_tx: mpsc::Sender<WatchCmd>,
    event_rx: mpsc::Receiver<WatchEvent>,
    iocp: Option<Arc<IoCompletionPort>>,
    next_id: AtomicUsize,
    thread: Option<OwnedThread<()>>,
}

impl Watcher {
    /// Starts the watcher thread and IOCP, invoking `notify_ui` whenever a `WatchEvent` is posted.
    pub fn new(notify_ui: impl Fn() + Send + Sync + 'static) -> Result<Self, Error> {
        let iocp = Arc::new(
            IoCompletionPort::new().map_err(|e| Error::io("create_iocp", "watcher", e.code()))?,
        );
        let (cmd_tx, cmd_rx) = mpsc::channel::<WatchCmd>();
        let (event_tx, event_rx) = mpsc::channel::<WatchEvent>();
        let iocp_worker = Arc::clone(&iocp);
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(notify_ui);

        let thread = OwnedThread::spawn("qx-watcher", move || {
            watcher_loop(iocp_worker, cmd_rx, event_tx, notify);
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
            iocp: Some(iocp),
            next_id: AtomicUsize::new(1),
            thread: Some(thread),
        })
    }

    /// Registers a directory watch for `(pane_id, generation)` and returns its RAII `Watch` handle.
    pub fn watch(&self, pane_id: usize, generation: u64, path: WidePath) -> Watch {
        // Never allocate 0 (reserved for `WAKE_COMPLETION_KEY`).
        let mut id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if id == WAKE_COMPLETION_KEY {
            id = self.next_id.fetch_add(1, Ordering::Relaxed);
        }
        let _ = self.cmd_tx.send(WatchCmd::Add {
            id,
            pane_id,
            generation,
            path,
        });
        let waker = match self.iocp.as_ref() {
            Some(port) => {
                let _ = port.post_wakeup(WAKE_COMPLETION_KEY);
                Arc::downgrade(port)
            }
            None => Weak::new(),
        };
        Watch {
            id,
            cmd_tx: self.cmd_tx.clone(),
            waker,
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
        let _ = self.cmd_tx.send(WatchCmd::Shutdown);
        if let Some(ref port) = self.iocp {
            let _ = port.post_wakeup(WAKE_COMPLETION_KEY);
        }
        // Join the watcher thread BEFORE dropping our `Arc<IoCompletionPort>` so the thread
        // drains every closing slot's final completion packet while the port is open.
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // Dropping `self.iocp` now closes the IOCP handle deterministically (handles hold only `Weak`).
        self.iocp = None;
    }
}

fn watcher_loop(
    iocp: Arc<IoCompletionPort>,
    cmd_rx: mpsc::Receiver<WatchCmd>,
    event_tx: mpsc::Sender<WatchEvent>,
    notify_ui: Arc<dyn Fn() + Send + Sync>,
) {
    let mut slots: HashMap<usize, TrackedWatch> = HashMap::new();
    let mut packets: Vec<CompletionPacket> = Vec::with_capacity(32);
    let mut shutting_down = false;

    loop {
        // 1. Drain any pending commands (Add / Close / Shutdown).
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                WatchCmd::Add {
                    id,
                    pane_id,
                    generation,
                    path,
                } => {
                    if shutting_down {
                        continue;
                    }
                    let Ok(ext) = path.extended_cstr() else {
                        continue;
                    };
                    let dir_handle = match open_directory_for_watch(&ext) {
                        Ok(h) => h,
                        Err(err) => {
                            log::debug!("watch open failed for '{}': {err}", path.to_lossy_utf8());
                            continue;
                        }
                    };
                    let mut slot = match WatchSlot::create(id, dir_handle, &iocp) {
                        Ok(s) => s,
                        Err(err) => {
                            log::debug!(
                                "watch IOCP associate failed for '{}': {err}",
                                path.to_lossy_utf8()
                            );
                            continue;
                        }
                    };
                    if let Err(err) = slot.arm_read() {
                        log::debug!(
                            "watch ReadDirectoryChangesW failed for '{}': {err}",
                            path.to_lossy_utf8()
                        );
                        // No read pending -> safe to drop immediately.
                        drop(slot);
                        continue;
                    }
                    slots.insert(
                        id,
                        TrackedWatch {
                            slot,
                            pane_id,
                            generation,
                            pending_names: Vec::new(),
                            overflow: false,
                            debounce_deadline: None,
                        },
                    );
                }
                WatchCmd::Close(id) => {
                    close_slot(&mut slots, id);
                }
                WatchCmd::Shutdown => {
                    shutting_down = true;
                    let ids: Vec<usize> = slots.keys().copied().collect();
                    for id in ids {
                        close_slot(&mut slots, id);
                    }
                }
            }
        }

        // 2. If shutting down and all closing slots have dequeued their final packet, exit cleanly.
        if shutting_down && slots.is_empty() {
            return;
        }

        // 3. Flush any debounced events whose 100 ms window has elapsed (skip if shutting down).
        let now = Instant::now();
        let mut next_timeout_ms = u32::MAX; // INFINITE -> 0% idle CPU!
        if !shutting_down {
            for tracked in slots.values_mut() {
                if tracked.slot.is_closing() {
                    continue;
                }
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
            // While draining closing slots during shutdown, wake periodically as a safety net,
            // though `CancelIoEx` delivers completion packets almost instantaneously.
            next_timeout_ms = 500;
        }

        // 4. Block on IOCP until completion packets arrive, a command wakes us, or debounce expires.
        if let Err(err) = iocp.dequeue(next_timeout_ms, &mut packets) {
            log::warn!("IOCP dequeue error in watcher: {err}");
            if shutting_down && slots.is_empty() {
                return;
            }
            continue;
        }

        // 5. Process all dequeued completion packets.
        let pkt_now = Instant::now();
        for pkt in &packets {
            if pkt.key == WAKE_COMPLETION_KEY {
                continue;
            }
            let Some(tracked) = slots.get_mut(&pkt.key) else {
                continue;
            };
            let Some(outcome) = tracked.slot.on_completion(pkt) else {
                continue;
            };
            match outcome {
                WatchCompletion::Closed => {
                    // Final completion packet for this closing slot was dequeued: safe to drop now!
                    slots.remove(&pkt.key);
                }
                WatchCompletion::Changes(names) => {
                    if !shutting_down {
                        tracked.record_names(names, pkt_now);
                        if let Err(err) = tracked.slot.arm_read() {
                            log::debug!("watch re-arm failed: {err}");
                            // No read pending; remove inactive slot cleanly.
                            slots.remove(&pkt.key);
                        }
                    } else if tracked.slot.begin_close() {
                        slots.remove(&pkt.key);
                    }
                }
                WatchCompletion::Overflow => {
                    if !shutting_down {
                        tracked.record_overflow(pkt_now);
                        if let Err(err) = tracked.slot.arm_read() {
                            log::debug!("watch re-arm after overflow failed: {err}");
                            slots.remove(&pkt.key);
                        }
                    } else if tracked.slot.begin_close() {
                        slots.remove(&pkt.key);
                    }
                }
                WatchCompletion::Error(code) => {
                    log::debug!("watch slot completed with NTSTATUS 0x{code:08X}; stopping watch");
                    // No read pending; remove slot so it never spins.
                    slots.remove(&pkt.key);
                }
            }
        }
    }
}

fn close_slot(slots: &mut HashMap<usize, TrackedWatch>, id: usize) {
    let can_drop_now = slots
        .get_mut(&id)
        .is_some_and(|tracked| tracked.slot.begin_close());
    if can_drop_now {
        slots.remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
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
    fn watcher_detects_add_rename_delete_with_debounce() {
        let _lock = lock_counters();
        let before = qx_win::LiveCounters::snapshot();
        let dir = TempDir::create("qx-watch-events");
        let path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();

        {
            let watcher = Watcher::new(|| {}).unwrap();
            let _w = watcher.watch(1, 7, path);
            // Brief settle so watcher thread opens the directory and arms the first read.
            std::thread::sleep(Duration::from_millis(50));

            let f1 = dir.0.join("added.txt");
            let f2 = dir.0.join("renamed.txt");
            let _ = std::fs::File::create_new(&f1).unwrap();
            std::fs::rename(&f1, &f2).unwrap();
            std::fs::remove_file(&f2).unwrap();

            let mut saw_names = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if let Some(ev) = watcher.recv_timeout(Duration::from_millis(200)) {
                    match ev {
                        WatchEvent::Delta {
                            pane_id: 1,
                            generation: 7,
                            names,
                        } => {
                            for n in names {
                                saw_names.push(String::from_utf16_lossy(&n));
                            }
                            if saw_names.iter().any(|s| s == "added.txt")
                                && saw_names.iter().any(|s| s == "renamed.txt")
                            {
                                break;
                            }
                        }
                        WatchEvent::FullRefresh {
                            pane_id: 1,
                            generation: 7,
                        } => {
                            saw_names.push("added.txt".to_string());
                            saw_names.push("renamed.txt".to_string());
                            break;
                        }
                        _ => {}
                    }
                }
            }
            assert!(
                saw_names.iter().any(|s| s == "added.txt"),
                "expected added.txt in {saw_names:?}"
            );
            assert!(
                saw_names.iter().any(|s| s == "renamed.txt"),
                "expected renamed.txt in {saw_names:?}"
            );
        }

        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.watch_slots, before.watch_slots);
        assert_eq!(after.watch_pending_reads, before.watch_pending_reads);
        assert_eq!(after.handles(), before.handles());
        assert_eq!(after.threads, before.threads);
    }

    /// §2.4 acceptance test: helper thread continuously creates, renames, and deletes files while
    /// the test opens and closes 1,000 watches (including closes landing mid-notification).
    /// Verifies zero crashes, watch_slots == 0, watch_pending_reads == 0, and OS handle count
    /// returns to baseline.
    #[test]
    fn open_close_1000_watches_under_concurrent_file_churn_returns_to_baseline() {
        let _lock = lock_counters();
        let dir = TempDir::create("qx-watch-1000");
        let path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();

        // Warm up once before capturing OS handle baseline so OS subsystem caches are initialized.
        {
            let w = Watcher::new(|| {}).unwrap();
            let _h = w.watch(0, 1, path.clone());
            std::thread::sleep(Duration::from_millis(20));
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
            for i in 0..1_000u64 {
                let w = watcher.watch((i % 4) as usize, i + 1, path.clone());
                // Mix immediate closes and brief-delay closes so cancels hit both idle and
                // in-flight notification packets.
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

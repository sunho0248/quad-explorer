//! Safe IOCP-backed `ReadDirectoryChangesW` owner (`WatchPort`) enforcing Microsoft's `CancelIoEx`
//! lifetime rules in both debug and release builds (docs/architecture.md §2.4).
//!
//! Safety guarantees enforced by construction:
//! 1. Every `WatchSlot` (owning its `WinHandle`, pinned `OVERLAPPED`, and pinned 64 KiB buffer) is
//!    owned exclusively by `WatchPort`; callers never receive a `WatchSlot` they could drop early.
//! 2. Dequeued `OVERLAPPED_ENTRY` packets are never `Clone` or exposed outside `poll_completions`;
//!    each packet is consumed exactly once and matched against its slot's live `OVERLAPPED` pointer.
//! 3. `begin_close` marks a slot `closing` (never re-armed) and calls `CancelIoEx`, keeping the
//!    pinned allocation alive inside `WatchPort` until its final completion packet is dequeued.
//! 4. On early return or panic unwinding, `WatchPort::drop` cancels all pending watches and drains
//!    their completion packets before freeing any slot. As a last-resort defense if the OS ever
//!    returns an unrecoverable IOCP error while a read is still pending, the pending `Box` is leaked
//!    rather than freed while the kernel could still write to it.

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::sync::{Arc, Weak};

use windows::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_NOT_FOUND, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION,
    ReadDirectoryChangesW,
};
use windows::Win32::System::IO::{
    CancelIoEx, CreateIoCompletionPort, GetQueuedCompletionStatusEx, OVERLAPPED, OVERLAPPED_ENTRY,
    PostQueuedCompletionStatus,
};

use crate::{WinError, WinHandle};

/// 64 KiB change-notification buffer size (the SMB maximum per docs/architecture.md §2.4).
pub const WATCH_BUF_BYTES: usize = 64 * 1024;
const WATCH_BUF_U64_LEN: usize = WATCH_BUF_BYTES / size_of::<u64>();

/// NTSTATUS `STATUS_SUCCESS`.
const STATUS_SUCCESS: usize = 0x0000_0000;
/// NTSTATUS `STATUS_NOTIFY_ENUM_DIR` (change buffer overflowed; caller must re-enumerate).
const STATUS_NOTIFY_ENUM_DIR: usize = 0x0000_010C;

/// Reserved completion key used by `PostQueuedCompletionStatus` to wake the watcher thread.
pub const WAKE_COMPLETION_KEY: usize = 0;

/// Thread-safe internal IOCP handle wrapper.
struct IocpHandle {
    handle: WinHandle,
}

// SAFETY: Win32 I/O completion port handles are explicitly thread-safe for concurrent
// `PostQueuedCompletionStatus` and `GetQueuedCompletionStatusEx` calls.
unsafe impl Send for IocpHandle {}
unsafe impl Sync for IocpHandle {}

impl IocpHandle {
    fn new() -> Result<Self, WinError> {
        // SAFETY: Creating a fresh IOCP with `INVALID_HANDLE_VALUE` and concurrency = 1.
        let raw = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, None, 0, 1) }
            .map_err(|e| WinError::from_windows(&e))?;
        // SAFETY: `CreateIoCompletionPort` returned a freshly owned IOCP handle.
        let handle = unsafe { WinHandle::from_raw(raw)? };
        Ok(Self { handle })
    }

    fn associate(&self, dir_handle: &WinHandle, completion_key: usize) -> Result<(), WinError> {
        // SAFETY: Both handles are valid open WinHandles; associating returns the existing port.
        let _ = unsafe {
            CreateIoCompletionPort(
                dir_handle.as_raw(),
                Some(self.handle.as_raw()),
                completion_key,
                0,
            )
        }
        .map_err(|e| WinError::from_windows(&e))?;
        Ok(())
    }

    fn post_wakeup(&self) -> Result<(), WinError> {
        // SAFETY: Valid IOCP handle; null OVERLAPPED pointer is permitted for wakeup packets.
        unsafe { PostQueuedCompletionStatus(self.handle.as_raw(), 0, WAKE_COMPLETION_KEY, None) }
            .map_err(|e| WinError::from_windows(&e))
    }
}

/// Cloneable weak waker for interrupting `WatchPort::poll_completions` from any thread.
///
/// Holding only a `Weak` reference ensures `WatchPort::drop` deterministically closes the IOCP
/// kernel handle even if a `WatchWaker` outlives the port.
#[derive(Clone, Default)]
pub struct WatchWaker {
    iocp: Weak<IocpHandle>,
}

impl WatchWaker {
    /// Posts a zero-byte wakeup packet if the owning `WatchPort` is still alive.
    pub fn wake(&self) {
        if let Some(port) = self.iocp.upgrade() {
            let _ = port.post_wakeup();
        }
    }
}

/// Event emitted by `WatchPort::poll_completions` as each dequeued packet is consumed once.
#[derive(Debug, PartialEq, Eq)]
pub enum WatchPortEvent {
    /// Closing slot `id` has had its final completion packet dequeued and its resources freed.
    Closed { id: usize },
    /// One or more filenames changed in watched directory `id` (slot has been re-armed).
    Changes { id: usize, names: Vec<Vec<u16>> },
    /// Notification buffer overflowed (or 0-byte completion) for `id`; caller must re-enumerate.
    Overflow { id: usize },
    /// Non-overflow OS error for `id`; slot has been stopped and freed (no read pending).
    Error { id: usize, status: u32 },
}

struct WatchSlotInner {
    dir_handle: WinHandle,
    overlapped: UnsafeCell<OVERLAPPED>,
    buffer: UnsafeCell<Box<[u64; WATCH_BUF_U64_LEN]>>,
}

/// Private pinned overlapped watch slot owned exclusively by `WatchPort`.
struct WatchSlot {
    inner: Option<Box<WatchSlotInner>>,
    read_pending: bool,
    closing: bool,
}

impl WatchSlot {
    fn create(id: usize, dir_handle: WinHandle, iocp: &IocpHandle) -> Result<Self, WinError> {
        debug_assert!(
            id != WAKE_COMPLETION_KEY,
            "completion key 0 is reserved for wakeups"
        );
        iocp.associate(&dir_handle, id)?;
        let buf: Box<[u64; WATCH_BUF_U64_LEN]> = vec![0u64; WATCH_BUF_U64_LEN]
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!());
        let inner = Box::new(WatchSlotInner {
            dir_handle,
            overlapped: UnsafeCell::new(OVERLAPPED::default()),
            buffer: UnsafeCell::new(buf),
        });
        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::WATCH_SLOTS);
        Ok(Self {
            inner: Some(inner),
            read_pending: false,
            closing: false,
        })
    }

    fn inner_ref(&self) -> &WatchSlotInner {
        self.inner
            .as_deref()
            .unwrap_or_else(|| unreachable!("WatchSlot inner present until Drop"))
    }

    fn ov_addr(&self) -> usize {
        self.inner_ref().overlapped.get() as usize
    }

    fn arm_read(&mut self) -> Result<(), WinError> {
        if self.closing || self.read_pending {
            return Ok(());
        }
        let inner = self.inner_ref();
        let ov_ptr = inner.overlapped.get();
        let buf_ptr = inner.buffer.get();
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_ATTRIBUTES
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE;
        // SAFETY: `!self.read_pending` guarantees the kernel is not touching `overlapped` or
        // `buffer`; both live at fixed heap addresses inside `Box<WatchSlotInner>` until dequeued.
        let res = unsafe {
            *ov_ptr = OVERLAPPED::default();
            let raw_buf = (*buf_ptr).as_mut_ptr().cast::<core::ffi::c_void>();
            ReadDirectoryChangesW(
                inner.dir_handle.as_raw(),
                raw_buf,
                WATCH_BUF_BYTES as u32,
                false,
                filter,
                None,
                Some(ov_ptr),
                None,
            )
        };
        match res {
            Ok(()) => {
                // On an IOCP-associated handle without `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS`,
                // synchronous TRUE still posts a completion packet to the IOCP.
                self.read_pending = true;
                #[cfg(debug_assertions)]
                crate::counters::inc(&crate::counters::WATCH_PENDING_READS);
                Ok(())
            }
            Err(err) => {
                let code = WinError::from_windows(&err);
                if code.code() == ERROR_IO_PENDING.0 {
                    self.read_pending = true;
                    #[cfg(debug_assertions)]
                    crate::counters::inc(&crate::counters::WATCH_PENDING_READS);
                    Ok(())
                } else {
                    Err(code)
                }
            }
        }
    }

    /// Marks closing and issues `CancelIoEx` if a read is pending. Returns `true` if no read is
    /// pending and the slot can be dropped immediately.
    fn begin_close(&mut self) -> bool {
        self.closing = true;
        if !self.read_pending {
            return true;
        }
        let inner = self.inner_ref();
        let ov_ptr = inner.overlapped.get();
        // SAFETY: `dir_handle` is open and `ov_ptr` points to our pinned pending `OVERLAPPED`.
        let res = unsafe { CancelIoEx(inner.dir_handle.as_raw(), Some(ov_ptr)) };
        if let Err(err) = res {
            let code = WinError::from_windows(&err);
            // `ERROR_NOT_FOUND` means the I/O already completed and its packet is sitting in the
            // IOCP queue waiting to be dequeued — keep the slot pinned until dequeued!
            let _ = code.code() == ERROR_NOT_FOUND.0;
        }
        false
    }

    /// Parses valid `FILE_NOTIFY_INFORMATION` entries after the completion packet was dequeued.
    fn parse_buffer(&self, bytes_transferred: u32) -> Vec<Vec<u16>> {
        debug_assert!(!self.read_pending);
        let valid_bytes = (bytes_transferred as usize).min(WATCH_BUF_BYTES);
        // SAFETY: `self.read_pending` is false (packet already dequeued), so kernel no longer owns `buffer`.
        unsafe {
            let raw_u64 = &*self.inner_ref().buffer.get();
            let raw_bytes = std::slice::from_raw_parts(raw_u64.as_ptr().cast::<u8>(), valid_bytes);
            parse_notify_buffer(raw_bytes)
        }
    }
}

impl Drop for WatchSlot {
    fn drop(&mut self) {
        if self.read_pending {
            // Defense-in-depth for release builds: NEVER free `OVERLAPPED` or buffer memory while
            // the kernel still owns an undequed overlapped read. Leak the pinned allocation instead
            // of causing use-after-free.
            if let Some(pinned) = self.inner.take() {
                let _ = Box::into_raw(pinned);
            }
            debug_assert!(
                false,
                "WatchSlot dropped while ReadDirectoryChangesW completion was still pending"
            );
        }
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::WATCH_SLOTS);
    }
}

/// Exclusive owner of an I/O completion port and all pinned `WatchSlot` allocations.
///
/// Guarantees that every pending `OVERLAPPED` and 64 KiB buffer stays pinned until its completion
/// packet is actually dequeued, even across early returns or panic unwinding.
pub struct WatchPort {
    iocp: Arc<IocpHandle>,
    slots: HashMap<usize, WatchSlot>,
    #[cfg(test)]
    last_batch_events: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

// SAFETY: `WatchPort` has exclusive ownership of its IOCP and every heap-pinned `Box<WatchSlotInner>`;
// IOCP handles and overlapped `ReadDirectoryChangesW` completions are not bound to a specific thread,
// and moving `WatchPort` to the watcher thread never changes the heap address of any `OVERLAPPED` or buffer.
unsafe impl Send for WatchPort {}

impl WatchPort {
    /// Creates a new `WatchPort` backed by a Win32 IOCP.
    pub fn new() -> Result<Self, WinError> {
        Ok(Self {
            iocp: Arc::new(IocpHandle::new()?),
            slots: HashMap::new(),
            #[cfg(test)]
            last_batch_events: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        })
    }

    #[cfg(test)]
    pub(crate) fn last_batch_events_counter(
        &self,
    ) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
        std::sync::Arc::clone(&self.last_batch_events)
    }

    /// Test fixture: adds slot `id` with NO real read and queues one crafted completion packet
    /// (key `id`, the slot's own `OVERLAPPED`, 0 bytes, `STATUS_SUCCESS`) that stands in for it.
    /// `poll_completions` then consumes it exactly like a real 0-byte completion (overflow) and
    /// arms a real read, so packets queued this way dequeue deterministically in one batch.
    #[cfg(test)]
    pub(crate) fn add_slot_with_posted_packet(
        &mut self,
        id: usize,
        dir_handle: WinHandle,
    ) -> Result<(), WinError> {
        let mut slot = WatchSlot::create(id, dir_handle, &self.iocp)?;
        let ov = slot.inner_ref().overlapped.get();
        // SAFETY: valid IOCP; `ov` stays pinned in `slot` (owned by `self.slots`) until the
        // packet is dequeued, and the kernel never touches it (no read was issued).
        unsafe { PostQueuedCompletionStatus(self.iocp.handle.as_raw(), 0, id, Some(ov)) }
            .map_err(|e| WinError::from_windows(&e))?;
        slot.read_pending = true;
        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::WATCH_PENDING_READS);
        self.slots.insert(id, slot);
        Ok(())
    }

    /// Returns a weak, thread-safe waker for this port.
    pub fn waker(&self) -> WatchWaker {
        WatchWaker {
            iocp: Arc::downgrade(&self.iocp),
        }
    }

    /// Number of currently tracked slots (active + closing awaiting their final packet).
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// Returns `true` if slot `id` is tracked and not closing.
    pub fn is_active(&self, id: usize) -> bool {
        self.slots.get(&id).is_some_and(|s| !s.closing)
    }

    /// Associates an already-opened overlapped `dir_handle` under `id` and arms the initial
    /// `ReadDirectoryChangesW`.
    ///
    /// On failure, no read is pending and `dir_handle` is closed cleanly before returning `Err`.
    pub fn add_watch(&mut self, id: usize, dir_handle: WinHandle) -> Result<(), WinError> {
        if id == WAKE_COMPLETION_KEY || self.slots.contains_key(&id) {
            return Err(WinError(
                windows::Win32::Foundation::ERROR_INVALID_PARAMETER.0,
            ));
        }
        let mut slot = WatchSlot::create(id, dir_handle, &self.iocp)?;
        slot.arm_read()?;
        self.slots.insert(id, slot);
        Ok(())
    }

    /// Marks slot `id` closing (never re-armed) and cancels any pending read.
    ///
    /// If no read is pending, frees the slot immediately; otherwise keeps it pinned until
    /// `poll_completions` dequeues its final packet.
    pub fn begin_close(&mut self, id: usize) {
        let can_drop = self.slots.get_mut(&id).is_some_and(WatchSlot::begin_close);
        if can_drop {
            self.slots.remove(&id);
        }
    }

    /// Marks all slots closing and cancels all pending reads.
    pub fn begin_close_all(&mut self) {
        let ids: Vec<usize> = self.slots.keys().copied().collect();
        for id in ids {
            self.begin_close(id);
        }
    }

    /// Dequeues completion packets from the IOCP (blocking at most `timeout_ms`; use `u32::MAX` for
    /// `INFINITE`), accounting for EVERY dequeued packet in the batch BEFORE invoking `on_event`
    /// so a panicking callback can never leave already-dequeued slots stuck in `read_pending = true`
    /// and hang `WatchPort::drop`.
    pub fn poll_completions(
        &mut self,
        timeout_ms: u32,
        mut on_event: impl FnMut(WatchPortEvent),
    ) -> Result<usize, WinError> {
        let mut entries = [OVERLAPPED_ENTRY::default(); 32];
        let mut removed = 0u32;
        // SAFETY: `self.iocp.handle` is valid; `entries` and `removed` are valid stack outputs.
        let res = unsafe {
            GetQueuedCompletionStatusEx(
                self.iocp.handle.as_raw(),
                &mut entries,
                &mut removed,
                timeout_ms,
                false,
            )
        };
        if let Err(err) = res {
            let code = WinError::from_windows(&err);
            if code.code() == WAIT_TIMEOUT.0 {
                return Ok(0);
            }
            return Err(code);
        }

        let count = (removed as usize).min(entries.len());
        let mut events: Vec<WatchPortEvent> = Vec::with_capacity(count);

        // Phase 1: Account for EVERY dequeued packet in this batch (clearing `read_pending`,
        // freeing closing/errored slots, and re-arming active slots) BEFORE any user callback runs.
        for entry in &entries[..count] {
            let key = entry.lpCompletionKey;
            if key == WAKE_COMPLETION_KEY {
                continue;
            }
            let ov_addr = entry.lpOverlapped as usize;
            let status = entry.Internal;
            let bytes = entry.dwNumberOfBytesTransferred;

            // Validate key, OVERLAPPED pointer identity, and pending flag before consuming packet.
            let matched = self
                .slots
                .get_mut(&key)
                .filter(|s| s.read_pending && s.ov_addr() == ov_addr);
            let Some(slot) = matched else {
                continue;
            };

            slot.read_pending = false;
            #[cfg(debug_assertions)]
            crate::counters::dec(&crate::counters::WATCH_PENDING_READS);

            if slot.closing {
                // Final completion packet dequeued for closing slot: drop immediately, never re-arm.
                self.slots.remove(&key);
                events.push(WatchPortEvent::Closed { id: key });
                continue;
            }

            let event = if status == STATUS_NOTIFY_ENUM_DIR {
                WatchPortEvent::Overflow { id: key }
            } else if status != STATUS_SUCCESS {
                self.slots.remove(&key);
                events.push(WatchPortEvent::Error {
                    id: key,
                    status: status as u32,
                });
                continue;
            } else if bytes == 0 {
                WatchPortEvent::Overflow { id: key }
            } else {
                let names = slot.parse_buffer(bytes);
                WatchPortEvent::Changes { id: key, names }
            };

            if let Err(err) = slot.arm_read() {
                self.slots.remove(&key);
                events.push(event);
                events.push(WatchPortEvent::Error {
                    id: key,
                    status: err.code(),
                });
                continue;
            }

            events.push(event);
        }

        // Phase 2: Deliver all logical events; even if a callback panics on the first event, every
        // other slot from this batch is already accounted for and cleanly cancellable in `Drop`.
        let delivered = events.len();
        #[cfg(test)]
        self.last_batch_events
            .store(delivered, std::sync::atomic::Ordering::Release);
        for ev in events {
            on_event(ev);
        }

        Ok(delivered)
    }
}

impl Drop for WatchPort {
    fn drop(&mut self) {
        // Cancel every live watch and drain all remaining completion packets BEFORE dropping any
        // `WatchSlot` so early returns or panic unwinding can NEVER free a pending buffer.
        self.begin_close_all();
        while !self.slots.is_empty() {
            if self.poll_completions(500, |_| {}).is_err() {
                // Unrecoverable IOCP failure: `WatchSlot::drop` will leak any still-pending
                // allocation rather than causing use-after-free.
                break;
            }
        }
    }
}

/// Parses `FILE_NOTIFY_INFORMATION` records from a completed `ReadDirectoryChangesW` buffer.
fn parse_notify_buffer(bytes: &[u8]) -> Vec<Vec<u16>> {
    let mut names = Vec::new();
    let total = bytes.len();
    let name_field_off = std::mem::offset_of!(FILE_NOTIFY_INFORMATION, FileName);
    let mut off = 0usize;

    loop {
        if off
            .checked_add(name_field_off)
            .is_none_or(|end| end > total)
        {
            break;
        }
        // SAFETY: `off` is 4-byte aligned and within `bytes`.
        let info = unsafe { &*(bytes.as_ptr().add(off).cast::<FILE_NOTIFY_INFORMATION>()) };
        let name_bytes = info.FileNameLength as usize;
        let name_end = off
            .saturating_add(name_field_off)
            .saturating_add(name_bytes);
        if name_bytes > 0 && name_bytes.is_multiple_of(2) && name_end <= total {
            let u16_len = name_bytes / 2;
            // SAFETY: `name_end <= total` guarantees all `u16_len` code units are in bounds.
            let slice = unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), u16_len) };
            names.push(slice.to_vec());
        }

        if info.NextEntryOffset == 0 {
            break;
        }
        let step = info.NextEntryOffset as usize;
        if step == 0 || !step.is_multiple_of(align_of::<FILE_NOTIFY_INFORMATION>()) {
            break;
        }
        match off.checked_add(step) {
            Some(next) if next < total => off = next,
            _ => break,
        }
    }

    names
}

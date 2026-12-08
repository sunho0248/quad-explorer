//! Safe IOCP-backed `ReadDirectoryChangesW` primitives enforcing the §2.4 pinning & shutdown rules.
//!
//! Invariant (docs/architecture.md §2.4):
//! The Windows kernel owns a `WatchSlot`'s `OVERLAPPED` and 64 KiB buffer until its completion
//! packet is actually dequeued via `GetQueuedCompletionStatusEx`. Therefore:
//! - Both `OVERLAPPED` and the 64 KiB buffer live at fixed heap addresses inside `Box<WatchSlotInner>`.
//! - `begin_close()` marks the slot `closing` (nothing re-arms it) and issues `CancelIoEx`.
//! - A closing slot stays alive and pinned until `on_completion()` processes its final dequeued packet.

use std::cell::UnsafeCell;

use windows::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_NOT_FOUND, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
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

/// A completion packet dequeued from an `IoCompletionPort`.
#[derive(Debug, Clone, Copy)]
pub struct CompletionPacket {
    pub key: usize,
    pub overlapped_addr: usize,
    pub status: usize,
    pub bytes_transferred: u32,
}

/// Owning wrapper for a Win32 I/O completion port (`CreateIoCompletionPort`).
pub struct IoCompletionPort {
    handle: WinHandle,
}

// SAFETY: Win32 I/O completion port handles are explicitly thread-safe for concurrent
// `PostQueuedCompletionStatus` and `GetQueuedCompletionStatusEx` calls.
unsafe impl Send for IoCompletionPort {}
unsafe impl Sync for IoCompletionPort {}

impl IoCompletionPort {
    /// Creates a new I/O completion port with concurrency = 1 (owned by the single watcher thread).
    pub fn new() -> Result<Self, WinError> {
        // SAFETY: Creating a fresh IOCP with `INVALID_HANDLE_VALUE` and no existing port.
        let raw = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, None, 0, 1) }
            .map_err(|e| WinError::from_windows(&e))?;
        // SAFETY: `CreateIoCompletionPort` returned a freshly owned IOCP handle.
        let handle = unsafe { WinHandle::from_raw(raw)? };
        Ok(Self { handle })
    }

    /// Associates a directory handle (opened with `FILE_FLAG_OVERLAPPED`) with this port.
    pub fn associate(&self, dir_handle: &WinHandle, completion_key: usize) -> Result<(), WinError> {
        // SAFETY: Both handles are valid open WinHandles; associating returns the existing port handle
        // (not a new handle to close).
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

    /// Posts a zero-byte wakeup packet to interrupt `dequeue()`.
    pub fn post_wakeup(&self, key: usize) -> Result<(), WinError> {
        // SAFETY: Valid IOCP handle; null OVERLAPPED pointer is permitted for wakeup packets.
        unsafe { PostQueuedCompletionStatus(self.handle.as_raw(), 0, key, None) }
            .map_err(|e| WinError::from_windows(&e))
    }

    /// Dequeues up to 32 completion packets, blocking at most `timeout_ms` (use `u32::MAX` for INFINITE).
    ///
    /// Returns `Ok(())` with `out` empty on `WAIT_TIMEOUT`.
    pub fn dequeue(
        &self,
        timeout_ms: u32,
        out: &mut Vec<CompletionPacket>,
    ) -> Result<(), WinError> {
        out.clear();
        let mut entries = [OVERLAPPED_ENTRY::default(); 32];
        let mut removed = 0u32;
        // SAFETY: `self.handle` is a valid IOCP handle; `entries` and `removed` are valid stack outputs.
        let res = unsafe {
            GetQueuedCompletionStatusEx(
                self.handle.as_raw(),
                &mut entries,
                &mut removed,
                timeout_ms,
                false,
            )
        };
        if let Err(err) = res {
            let code = WinError::from_windows(&err);
            if code.code() == WAIT_TIMEOUT.0 {
                return Ok(());
            }
            return Err(code);
        }
        let count = (removed as usize).min(entries.len());
        out.reserve(count);
        for entry in &entries[..count] {
            out.push(CompletionPacket {
                key: entry.lpCompletionKey,
                overlapped_addr: entry.lpOverlapped as usize,
                status: entry.Internal,
                bytes_transferred: entry.dwNumberOfBytesTransferred,
            });
        }
        Ok(())
    }
}

/// Outcome of processing a dequeued IOCP completion packet for a `WatchSlot`.
#[derive(Debug, PartialEq, Eq)]
pub enum WatchCompletion {
    /// Slot is closing and its final packet has been dequeued; caller MUST drop the slot now.
    Closed,
    /// One or more filenames changed in the watched directory.
    Changes(Vec<Vec<u16>>),
    /// Buffer overflowed (`STATUS_NOTIFY_ENUM_DIR` or 0-byte completion); caller must re-enumerate.
    Overflow,
    /// Non-overflow OS error (e.g. watched directory deleted or share disconnected).
    Error(u32),
}

struct WatchSlotInner {
    dir_handle: WinHandle,
    overlapped: UnsafeCell<OVERLAPPED>,
    buffer: UnsafeCell<Box<[u64; WATCH_BUF_U64_LEN]>>,
}

/// Pinned overlapped directory-watch slot owned exclusively by the watcher thread.
///
/// Even if `WatchSlot` is moved inside a collection, `inner: Box<WatchSlotInner>` keeps both
/// `OVERLAPPED` and the 64 KiB buffer at invariant heap addresses until dropped after the final
/// IOCP completion packet is dequeued.
pub struct WatchSlot {
    id: usize,
    inner: Box<WatchSlotInner>,
    read_pending: bool,
    closing: bool,
}

impl WatchSlot {
    /// Creates a new `WatchSlot`, associates `dir_handle` with `iocp` under `id`, and tracks it
    /// in the debug live watch-slot counter.
    pub fn create(
        id: usize,
        dir_handle: WinHandle,
        iocp: &IoCompletionPort,
    ) -> Result<Self, WinError> {
        debug_assert!(
            id != WAKE_COMPLETION_KEY,
            "completion key 0 is reserved for wakeups"
        );
        iocp.associate(&dir_handle, id)?;
        let inner = Box::new(WatchSlotInner {
            dir_handle,
            overlapped: UnsafeCell::new(OVERLAPPED::default()),
            buffer: UnsafeCell::new(
                vec![0u64; WATCH_BUF_U64_LEN]
                    .into_boxed_slice()
                    .try_into()
                    .unwrap_or_else(|_| unreachable!()),
            ),
        });
        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::WATCH_SLOTS);
        Ok(Self {
            id,
            inner,
            read_pending: false,
            closing: false,
        })
    }

    pub fn id(&self) -> usize {
        self.id
    }

    pub fn is_closing(&self) -> bool {
        self.closing
    }

    pub fn is_read_pending(&self) -> bool {
        self.read_pending
    }

    /// Arms an overlapped `ReadDirectoryChangesW` on this slot's pinned `OVERLAPPED` and 64 KiB buffer.
    ///
    /// Never re-arms a slot that is `closing` or already has a pending read.
    pub fn arm_read(&mut self) -> Result<(), WinError> {
        if self.closing || self.read_pending {
            return Ok(());
        }
        let ov_ptr = self.inner.overlapped.get();
        let buf_ptr = self.inner.buffer.get();
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_ATTRIBUTES
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE;
        // SAFETY: `!self.read_pending` guarantees the kernel is not currently touching `overlapped`
        // or `buffer`; both live at fixed heap addresses inside `self.inner` until the completion
        // packet is dequeued.
        let res = unsafe {
            *ov_ptr = OVERLAPPED::default();
            let raw_buf = (*buf_ptr).as_mut_ptr().cast::<core::ffi::c_void>();
            ReadDirectoryChangesW(
                self.inner.dir_handle.as_raw(),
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
                // On an IOCP-associated overlapped handle (without SKIP_COMPLETION_PORT_ON_SUCCESS),
                // a synchronous TRUE return STILL posts a completion packet to the IOCP.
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

    /// Marks this slot `closing` (never re-armed) and cancels any pending overlapped read.
    ///
    /// Returns `true` if no read is pending and the slot can be dropped immediately; returns
    /// `false` if a read is pending and the caller MUST keep this slot pinned until its completion
    /// packet is dequeued from the IOCP.
    pub fn begin_close(&mut self) -> bool {
        self.closing = true;
        if !self.read_pending {
            return true;
        }
        let ov_ptr = self.inner.overlapped.get();
        // SAFETY: `self.inner.dir_handle` is open and `ov_ptr` points to the pending `OVERLAPPED`.
        let res = unsafe { CancelIoEx(self.inner.dir_handle.as_raw(), Some(ov_ptr)) };
        if let Err(err) = res {
            let code = WinError::from_windows(&err);
            // `ERROR_NOT_FOUND` means the I/O already completed and its packet is sitting in the
            // IOCP queue waiting to be dequeued — keep the slot pinned until we dequeue it!
            if code.code() != ERROR_NOT_FOUND.0 {
                // Unexpected cancel error; still keep slot pinned until packet arrives.
                let _ = HANDLE::default();
            }
        }
        false
    }

    /// Handles a dequeued IOCP completion packet for this slot.
    ///
    /// Returns `None` if the packet's `OVERLAPPED` pointer does not match this slot.
    pub fn on_completion(&mut self, pkt: &CompletionPacket) -> Option<WatchCompletion> {
        let expected = self.inner.overlapped.get() as usize;
        if pkt.overlapped_addr != expected {
            return None;
        }
        debug_assert!(
            self.read_pending,
            "completion received when no read was pending"
        );
        self.read_pending = false;
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::WATCH_PENDING_READS);

        if self.closing {
            return Some(WatchCompletion::Closed);
        }

        if pkt.status == STATUS_NOTIFY_ENUM_DIR {
            return Some(WatchCompletion::Overflow);
        }
        if pkt.status != STATUS_SUCCESS {
            return Some(WatchCompletion::Error(pkt.status as u32));
        }
        if pkt.bytes_transferred == 0 {
            return Some(WatchCompletion::Overflow);
        }

        let valid_bytes = (pkt.bytes_transferred as usize).min(WATCH_BUF_BYTES);
        // SAFETY: `self.read_pending` is now false (packet dequeued), so kernel no longer accesses `buffer`.
        let names = unsafe {
            let raw_u64 = &*self.inner.buffer.get();
            let raw_bytes = std::slice::from_raw_parts(raw_u64.as_ptr().cast::<u8>(), valid_bytes);
            parse_notify_buffer(raw_bytes)
        };
        Some(WatchCompletion::Changes(names))
    }
}

impl Drop for WatchSlot {
    fn drop(&mut self) {
        debug_assert!(
            !self.read_pending,
            "WatchSlot dropped while ReadDirectoryChangesW completion was still pending"
        );
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::WATCH_SLOTS);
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

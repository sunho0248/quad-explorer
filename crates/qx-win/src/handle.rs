//! RAII wrappers for kernel handles (`WinHandle`, `FindHandle`).

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::FindClose;
use windows::Win32::System::IO::CancelSynchronousIo;
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenThread, THREAD_SYNCHRONIZE, THREAD_TERMINATE,
};

use crate::WinError;

/// Owning wrapper for a Win32 kernel handle (`CloseHandle` via `OwnedHandle`).
#[derive(Debug)]
pub struct WinHandle {
    inner: OwnedHandle,
}

impl WinHandle {
    /// Takes ownership of a raw Win32 `HANDLE`.
    ///
    /// # Safety
    /// `raw` must be a valid, owned handle closable with `CloseHandle`.
    pub unsafe fn from_raw(raw: HANDLE) -> Result<Self, WinError> {
        if raw.is_invalid() || raw == INVALID_HANDLE_VALUE || raw.0.is_null() {
            return Err(WinError::last());
        }
        // SAFETY: Caller guarantees `raw` is a valid, exclusively owned handle.
        let inner = unsafe { OwnedHandle::from_raw_handle(raw.0) };
        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::WIN_HANDLES);
        Ok(Self { inner })
    }

    /// Opens a real, shareable handle to the current thread with `THREAD_TERMINATE`
    /// (required by Win32 `CancelSynchronousIo`) and `THREAD_SYNCHRONIZE`.
    pub fn open_current_thread() -> Result<Self, WinError> {
        // SAFETY: `GetCurrentThreadId` and `OpenThread` are safe with valid access flags.
        let tid = unsafe { GetCurrentThreadId() };
        let h = unsafe { OpenThread(THREAD_TERMINATE | THREAD_SYNCHRONIZE, false, tid) }
            .map_err(|e| WinError::from_windows(&e))?;
        // SAFETY: `OpenThread` returned a freshly owned handle.
        unsafe { Self::from_raw(h) }
    }

    /// Returns the raw `HANDLE` for FFI calls inside `qx-win`.
    pub(crate) fn as_raw(&self) -> HANDLE {
        HANDLE(self.inner.as_raw_handle())
    }

    /// Requests cancellation of any pending synchronous I/O on this thread handle.
    ///
    /// Returns `Ok(true)` if an I/O was cancelled, `Ok(false)` if none was in flight
    /// (`ERROR_NOT_FOUND`), or `Err` on unexpected error.
    pub fn cancel_synchronous_io(&self) -> Result<bool, WinError> {
        // SAFETY: `self.as_raw()` is a valid open thread handle while `&self` is borrowed.
        match unsafe { CancelSynchronousIo(self.as_raw()) } {
            Ok(()) => Ok(true),
            Err(e) => {
                let code = WinError::from_windows(&e);
                // ERROR_NOT_FOUND (1168): no synchronous I/O currently pending on that thread.
                if code.code() == windows::Win32::Foundation::ERROR_NOT_FOUND.0 {
                    Ok(false)
                } else {
                    Err(code)
                }
            }
        }
    }

    /// Reads 1 byte synchronously from this handle (used in tests to block inside the kernel so
    /// `CancelSynchronousIo` can be exercised directly on a real Win32 blocking I/O call).
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn read_one_byte(&self) -> Result<u32, WinError> {
        use windows::Win32::Storage::FileSystem::ReadFile;
        let mut byte = [0u8; 1];
        let mut n = 0u32;
        // SAFETY: `self.as_raw()` is a valid readable handle and `byte`/`n` are valid stack refs.
        unsafe { ReadFile(self.as_raw(), Some(&mut byte), Some(&mut n), None) }
            .map(|()| n)
            .map_err(|e| WinError::from_windows(&e))
    }
}

/// Creates a wrapped anonymous Win32 pipe `(read_end, write_end)` for synchronous I/O cancel tests.
#[cfg(any(test, feature = "test-helpers"))]
pub fn create_blocking_pipe() -> Result<(WinHandle, WinHandle), WinError> {
    use windows::Win32::System::Pipes::CreatePipe;
    let (mut read_raw, mut write_raw) = (HANDLE::default(), HANDLE::default());
    // SAFETY: Valid output HANDLE pointers; immediately wrapped in `WinHandle`.
    unsafe { CreatePipe(&mut read_raw, &mut write_raw, None, 0) }
        .map_err(|e| WinError::from_windows(&e))?;
    // SAFETY: Both handles were freshly created by `CreatePipe`.
    let read_end = unsafe { WinHandle::from_raw(read_raw)? };
    let write_end = unsafe { WinHandle::from_raw(write_raw)? };
    Ok((read_end, write_end))
}

impl Drop for WinHandle {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::WIN_HANDLES);
        // `self.inner: OwnedHandle` calls `CloseHandle` automatically.
    }
}

/// Owning wrapper for a `FindFirstFileExW` search handle (`FindClose`).
#[derive(Debug)]
pub struct FindHandle {
    raw: HANDLE,
}

impl FindHandle {
    /// Takes ownership of a raw search handle returned by `FindFirstFileExW`.
    ///
    /// # Safety
    /// `raw` must be a valid handle returned by `FindFirstFileExW`.
    pub unsafe fn from_raw(raw: HANDLE) -> Result<Self, WinError> {
        if raw.is_invalid() || raw == INVALID_HANDLE_VALUE || raw.0.is_null() {
            return Err(WinError::last());
        }
        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::FIND_HANDLES);
        Ok(Self { raw })
    }

    pub fn as_raw(&self) -> HANDLE {
        self.raw
    }
}

impl Drop for FindHandle {
    #[allow(clippy::disallowed_methods)] // FindHandle is the sole owner of FindClose.
    fn drop(&mut self) {
        // SAFETY: `self.raw` is a valid search handle owned exclusively by `self`.
        let _ = unsafe { FindClose(self.raw) };
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::FIND_HANDLES);
    }
}

//! RAII wrappers for COM initialization and shell task-memory PIDLs.

use std::ffi::c_void;
use std::marker::PhantomData;

use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, COINIT_MULTITHREADED, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};

use crate::WinError;

/// RAII guard for single-threaded apartment COM initialization on the current thread.
///
/// `!Send` and `!Sync` because `CoUninitialize` must run on the exact thread that called
/// `CoInitializeEx`.
#[derive(Debug)]
pub struct ComInit {
    _not_send_sync: PhantomData<*mut ()>,
}

impl ComInit {
    /// Initializes COM in single-threaded apartment mode on the current thread.
    pub fn sta() -> Result<Self, WinError> {
        // SAFETY: `CoInitializeEx` with `None` reserved pointer and valid flags.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if hr.is_ok() {
            #[cfg(debug_assertions)]
            crate::counters::inc(&crate::counters::COM_INITS);
            Ok(Self {
                _not_send_sync: PhantomData,
            })
        } else {
            Err(WinError(hr.0 as u32))
        }
    }

    /// Initializes COM in multi-threaded apartment mode on the current thread.
    pub fn mta() -> Result<Self, WinError> {
        // SAFETY: `CoInitializeEx` with `None` reserved pointer and valid flags.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            #[cfg(debug_assertions)]
            crate::counters::inc(&crate::counters::COM_INITS);
            Ok(Self {
                _not_send_sync: PhantomData,
            })
        } else {
            Err(WinError(hr.0 as u32))
        }
    }
}

impl Drop for ComInit {
    #[allow(clippy::disallowed_methods)] // ComInit is the sole owner of CoUninitialize.
    fn drop(&mut self) {
        // SAFETY: Matches the successful `CoInitializeEx` on this same thread.
        unsafe { CoUninitialize() };
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::COM_INITS);
    }
}

/// RAII wrapper for a shell PIDL allocated via `CoTaskMemAlloc` (`CoTaskMemFree` on drop).
#[derive(Debug)]
pub struct Pidl {
    ptr: *mut c_void,
}

// SAFETY: PIDLs are plain immutable byte blobs allocated on the process COM task heap.
unsafe impl Send for Pidl {}

impl Pidl {
    /// Takes ownership of a non-null task-memory PIDL pointer.
    ///
    /// # Safety
    /// `ptr` must be a non-null pointer allocated by the COM task allocator.
    pub unsafe fn from_raw(ptr: *mut c_void) -> Option<Self> {
        if ptr.is_null() {
            return None;
        }
        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::PIDLS);
        Some(Self { ptr })
    }

    pub fn as_ptr(&self) -> *const c_void {
        self.ptr
    }
}

impl Drop for Pidl {
    #[allow(clippy::disallowed_methods)] // Pidl is the sole owner of CoTaskMemFree.
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated by the COM task allocator and is exclusively owned.
        unsafe { CoTaskMemFree(Some(self.ptr)) };
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::PIDLS);
    }
}

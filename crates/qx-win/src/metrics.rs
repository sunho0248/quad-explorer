//! External process measurement helpers (memory, handles, GDI/USER objects, threads, CPU time).

use std::os::windows::io::AsRawHandle;
use std::process::Child;

use windows::Win32::Foundation::{FILETIME, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{
    GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources, GetProcessHandleCount,
    GetProcessTimes, GetSystemTimes,
};

use crate::{WinError, WinHandle};

/// Snapshot of an external process's resource footprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessMetrics {
    pub private_bytes: usize,
    pub working_set_bytes: usize,
    pub handles: u32,
    pub gdi_objects: u32,
    pub user_objects: u32,
    pub threads: u32,
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

/// Returns total kernel + user CPU time consumed by `child` in milliseconds.
pub fn process_cpu_ms(child: &Child) -> Result<f64, WinError> {
    let h = HANDLE(child.as_raw_handle());
    let (mut c, mut e, mut k, mut u) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: `h` is the valid process handle of `child`.
    unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) }
        .map_err(|err| WinError::from_windows(&err))?;
    let ticks = filetime_to_u64(k).saturating_add(filetime_to_u64(u));
    Ok(ticks as f64 / 10_000.0)
}

/// Captures memory, handle, GDI, USER, and thread counts for `child`.
pub fn process_snapshot(child: &Child, pid: u32) -> Result<ProcessMetrics, WinError> {
    let h = HANDLE(child.as_raw_handle());
    let mut mem = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    let mut handles = 0u32;
    // SAFETY: `h` is a valid process handle and `mem` has its `cb` initialized.
    let (gdi, user) = unsafe {
        GetProcessMemoryInfo(
            h,
            (&mut mem as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            mem.cb,
        )
        .map_err(|err| WinError::from_windows(&err))?;
        GetProcessHandleCount(h, &mut handles).map_err(|err| WinError::from_windows(&err))?;
        (
            GetGuiResources(h, GR_GDIOBJECTS),
            GetGuiResources(h, GR_USEROBJECTS),
        )
    };
    let threads = count_process_threads(pid)?;
    Ok(ProcessMetrics {
        private_bytes: mem.PrivateUsage,
        working_set_bytes: mem.WorkingSetSize,
        handles,
        gdi_objects: gdi,
        user_objects: user,
        threads,
    })
}

/// Counts OS threads belonging to `pid` using a `WinHandle`-wrapped Toolhelp snapshot.
pub fn count_process_threads(pid: u32) -> Result<u32, WinError> {
    Ok(process_thread_ids(pid)?.len() as u32)
}

/// Thread ids of `pid` from a Toolhelp snapshot.
pub fn process_thread_ids(pid: u32) -> Result<Vec<u32>, WinError> {
    // SAFETY: `CreateToolhelp32Snapshot` returns a kernel handle immediately wrapped in `WinHandle`.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }
        .map_err(|err| WinError::from_windows(&err))?;
    let snap = unsafe { WinHandle::from_raw(raw)? };

    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut ids = Vec::new();
    // SAFETY: `snap` is a valid Toolhelp snapshot handle; `entry.dwSize` is initialized.
    unsafe {
        if Thread32First(snap.as_raw(), &mut entry).is_ok() {
            loop {
                if entry.th32OwnerProcessID == pid {
                    ids.push(entry.th32ThreadID);
                }
                if Thread32Next(snap.as_raw(), &mut entry).is_err() {
                    break;
                }
            }
        }
    }
    Ok(ids)
}

/// One thread of another process: CPU cycles so far, creation time, description, and Win32 start
/// address (when queryable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadSample {
    pub tid: u32,
    /// `QueryThreadCycleTime`: exact, unlike the 15.625 ms-tick `GetProcessTimes` counters.
    pub cycles: u64,
    pub created: u64,
    /// `GetThreadDescription` (Rust sets it from the thread name), empty when unnamed.
    pub name: String,
    /// Win32 thread start address from `NtQueryInformationThread(ThreadQuerySetWin32StartAddress)`.
    pub start_address: Option<usize>,
}

const THREAD_QUERY_SET_WIN32_START_ADDRESS: u32 = 9;

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationThread(
        thread_handle: HANDLE,
        thread_information_class: u32,
        thread_information: *mut std::ffi::c_void,
        thread_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

/// Samples every thread of `pid`. Threads that exit between the snapshot and the query are
/// skipped.
pub fn process_thread_samples(pid: u32) -> Result<Vec<ThreadSample>, WinError> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::System::Threading::{
        GetThreadDescription, GetThreadTimes, OpenThread, THREAD_QUERY_INFORMATION,
        THREAD_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::System::WindowsProgramming::QueryThreadCycleTime;
    let mut out = Vec::new();
    for tid in process_thread_ids(pid)? {
        // Prefer `THREAD_QUERY_INFORMATION` so `NtQueryInformationThread` can read the Win32 start
        // address; fall back to `THREAD_QUERY_LIMITED_INFORMATION` if restricted.
        // SAFETY: the returned handle is immediately owned by `WinHandle`.
        let Ok(raw) = (unsafe {
            OpenThread(THREAD_QUERY_INFORMATION, false, tid)
                .or_else(|_| OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, tid))
        }) else {
            continue;
        };
        let th = unsafe { WinHandle::from_raw(raw)? };
        let mut cycles = 0u64;
        let (mut c, mut e, mut k, mut u) = Default::default();
        // SAFETY: `th` is a valid thread handle with query access; out-pointers are locals.
        let ok = unsafe {
            QueryThreadCycleTime(th.as_raw(), &mut cycles).is_ok()
                && GetThreadTimes(th.as_raw(), &mut c, &mut e, &mut k, &mut u).is_ok()
        };
        if !ok {
            continue;
        }
        // SAFETY: on success the description is a LocalAlloc'd NUL-terminated string we free.
        let name = unsafe {
            match GetThreadDescription(th.as_raw()) {
                Ok(p) if !p.is_null() => {
                    let s = p.to_string().unwrap_or_default();
                    let _ = LocalFree(Some(HLOCAL(p.0.cast())));
                    s
                }
                _ => String::new(),
            }
        };
        let mut start_addr = 0usize;
        // SAFETY: `th` is a valid thread handle and `start_addr` matches `usize` pointer width.
        let nt_status = unsafe {
            NtQueryInformationThread(
                th.as_raw(),
                THREAD_QUERY_SET_WIN32_START_ADDRESS,
                (&mut start_addr as *mut usize).cast::<std::ffi::c_void>(),
                size_of::<usize>() as u32,
                std::ptr::null_mut(),
            )
        };
        let start_address = (nt_status == 0 && start_addr != 0).then_some(start_addr);
        out.push(ThreadSample {
            tid,
            cycles,
            created: filetime_to_u64(c),
            name,
            start_address,
        });
    }
    Ok(out)
}

/// Returns `(gdi_objects, user_objects)` for the current process from `GetGuiResources`.
pub fn current_process_gui_counts() -> (u32, u32) {
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for `GetGuiResources`.
    unsafe {
        let h = GetCurrentProcess();
        (
            GetGuiResources(h, GR_GDIOBJECTS),
            GetGuiResources(h, GR_USEROBJECTS),
        )
    }
}

/// Returns the current process's open OS handle count via `GetProcessHandleCount`.
pub fn current_process_handle_count() -> Result<u32, WinError> {
    let mut handles = 0u32;
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for `GetProcessHandleCount`.
    unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut handles) }
        .map_err(|e| WinError::from_windows(&e))?;
    Ok(handles)
}

/// Returns the current process's private memory usage in bytes via `GetProcessMemoryInfo`.
pub fn current_process_private_bytes() -> Result<usize, WinError> {
    let mut mem = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    // SAFETY: `GetCurrentProcess` is valid and `mem.cb` is initialized.
    unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut mem as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            mem.cb,
        )
    }
    .map_err(|e| WinError::from_windows(&e))?;
    Ok(mem.PrivateUsage)
}

/// Whole-machine CPU busy percentage over `sample_ms` milliseconds across all cores.
pub fn system_busy_percent(sample_ms: u64) -> f64 {
    let read = || {
        let (mut idle, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: Valid stack structs.
        let _ = unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) };
        let i = filetime_to_u64(idle) as f64;
        let t = (filetime_to_u64(kernel) + filetime_to_u64(user)) as f64;
        (i, t)
    };
    let (i0, t0) = read();
    std::thread::sleep(std::time::Duration::from_millis(sample_ms));
    let (i1, t1) = read();
    100.0 * (1.0 - (i1 - i0) / (t1 - t0).max(1.0))
}

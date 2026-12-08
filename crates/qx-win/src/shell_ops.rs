//! Windows shell file operations: Recycle Bin (`IFileOperation::DeleteItems` with
//! `IFileOperationProgressSink`) and optional Windows context menu (`IContextMenu3`), per
//! docs/architecture.md §3.2 and §3.3.
//!
//! All COM objects are scoped to the calling STA thread, never stored in any `static`, and
//! followed by `CoFreeUnusedLibrariesEx` once dropped. Every PIDL and menu is RAII-wrapped.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{E_ABORT, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, GetDiskFreeSpaceExW, GetFileAttributesExW, GetFileExInfoStandard,
    GetVolumeNameForVolumeMountPointW, WIN32_FILE_ATTRIBUTE_DATA,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoFreeUnusedLibrariesEx};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    CMF_EXPLORE, CMF_NORMAL, CMIC_MASK_PTINVOKE, CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX,
    FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_WANTNUKEWARNING, FOFX_RECYCLEONDELETE, FileOperation,
    IContextMenu, IContextMenu2, IContextMenu3, IFileOperation, IFileOperationProgressSink,
    IFileOperationProgressSink_Impl, ILFindLastID, IShellFolder, IShellItem, SEE_MASK_UNICODE,
    SHBindToParent, SHCreateShellItemArrayFromIDLists, SHParseDisplayName, SHQUERYRBINFO,
    SHQueryRecycleBinW, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GWLP_USERDATA, PostMessageW, SW_SHOWNORMAL, SetForegroundWindow,
    SetWindowLongPtrW, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_DRAWITEM,
    WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR, WM_NULL, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{Error, HRESULT, Interface, PCSTR, PCWSTR, implement};

use crate::user::{SharedCursor, WindowSpec, get_window_user_data, register_window_class};
use crate::{Menu, OwnedWindow, Pidl, WideCStr, WideCString, WinError};

/// `COPYENGINE_E_USER_CANCELLED` (`0x80270000`) — standard abort HRESULT for `IFileOperation`.
const COPYENGINE_E_USER_CANCELLED: HRESULT = HRESULT(0x8027_0000u32 as i32);

/// Result of `SHQueryRecycleBinW` for a volume root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecycleBinInfo {
    pub size_bytes: u64,
    pub num_items: u64,
}

/// Queries the Recycle Bin item count and size for `root` (e.g. `C:\`).
pub fn query_recycle_bin(root: &WideCStr) -> Result<RecycleBinInfo, WinError> {
    let mut info = SHQUERYRBINFO {
        cbSize: size_of::<SHQUERYRBINFO>() as u32,
        i64Size: 0,
        i64NumItems: 0,
    };
    // SAFETY: `root` is validated NUL-terminated UTF-16; `info.cbSize` is initialized.
    unsafe { SHQueryRecycleBinW(root.as_pcwstr(), &mut info) }
        .map_err(|e| WinError::from_windows(&e))?;
    Ok(RecycleBinInfo {
        size_bytes: info.i64Size.max(0) as u64,
        num_items: info.i64NumItems.max(0) as u64,
    })
}

fn read_volume_bitbucket_dword(root: &WideCStr, value_name: &str) -> Option<u32> {
    let mut vol_name = [0u16; 64];
    // SAFETY: `root` is validated NUL-terminated UTF-16; `vol_name` is a writable stack buffer.
    unsafe { GetVolumeNameForVolumeMountPointW(root.as_pcwstr(), &mut vol_name) }.ok()?;
    let len = vol_name
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(vol_name.len());
    let s = String::from_utf16_lossy(&vol_name[..len]);
    let open = s.find('{')?;
    let close = s.rfind('}')?;
    if open >= close {
        return None;
    }
    let guid = &s[open..=close];
    let subkey =
        format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{guid}");
    let subkey_w = WideCString::new(&subkey).ok()?;
    let val_w = WideCString::new(value_name).ok()?;
    let mut dword: u32 = 0;
    let mut cb = size_of::<u32>() as u32;
    // SAFETY: Validated NUL-terminated UTF-16 subkey/value names and DWORD buffer.
    let res = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey_w.as_pcwstr(),
            val_w.as_pcwstr(),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut dword as *mut u32).cast()),
            Some(&mut cb),
        )
    };
    res.is_ok().then_some(dword)
}

/// Estimates the Recycle Bin capacity (in bytes) for a drive root (`X:\`), using the user's
/// `BitBucket\Volume\{GUID}\MaxCapacity` (MiB) if configured or Windows's default volume quota.
fn volume_recycle_capacity_bytes(root: &WideCStr) -> Option<u64> {
    if let Some(mb) = read_volume_bitbucket_dword(root, "MaxCapacity")
        && mb > 0
    {
        return Some(u64::from(mb).saturating_mul(1024 * 1024));
    }
    let mut total_bytes = 0u64;
    // SAFETY: `root` is validated NUL-terminated UTF-16; `total_bytes` is a writable `u64`.
    unsafe { GetDiskFreeSpaceExW(root.as_pcwstr(), None, Some(&mut total_bytes), None) }.ok()?;
    const FORTY_GIB: u64 = 40 * 1024 * 1024 * 1024;
    let cap = (total_bytes.min(FORTY_GIB) / 10)
        .saturating_add(total_bytes.saturating_sub(FORTY_GIB) / 20);
    Some(cap)
}

fn item_exceeds_recycle_capacity(plain_path: &WideCString) -> bool {
    let slice = plain_path.as_slice_without_nul();
    if slice.len() < 3 || slice[1] != b':' as u16 || slice[2] != b'\\' as u16 {
        return false;
    }
    let mut data = WIN32_FILE_ATTRIBUTE_DATA::default();
    // SAFETY: `plain_path` is NUL-terminated UTF-16; `data` matches `GetFileExInfoStandard`.
    if unsafe {
        GetFileAttributesExW(
            plain_path.as_pcwstr(),
            GetFileExInfoStandard,
            (&mut data as *mut WIN32_FILE_ATTRIBUTE_DATA).cast::<c_void>(),
        )
    }
    .is_err()
    {
        return false;
    }
    if (data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return false;
    }
    let file_size = (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow);
    let Ok(root) = WideCString::from_utf16(&[slice[0], b':' as u16, b'\\' as u16]) else {
        return false;
    };
    let Some(cap) = volume_recycle_capacity_bytes(&root) else {
        return false;
    };
    file_size > cap
}

/// Checks whether a local drive root (e.g. `C:\`) has an active Recycle Bin (§3.2).
///
/// Returns `false` for network drives, drives where `SHQueryRecycleBinW` fails, or volumes whose
/// per-user `BitBucket\Volume\{GUID}\NukeOnDelete` setting is enabled.
pub fn can_volume_recycle(root: &WideCStr) -> bool {
    if crate::fs::drive_root_is_local(root) != Some(true) {
        return false;
    }
    if query_recycle_bin(root).is_err() {
        return false;
    }
    if read_volume_bitbucket_dword(root, "NukeOnDelete").unwrap_or(0) != 0 {
        return false;
    }
    true
}

/// Raw callback event captured from `IFileOperationProgressSink::PostDeleteItem`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellDeleteEvent {
    /// Source item path reported by `psiItem`, if readable.
    pub item_path: Option<Vec<u16>>,
    /// Raw HRESULT passed to `PostDeleteItem`.
    pub hr: i32,
    /// True iff `psiNewlyCreated` was non-NULL (restorable Recycle Bin item).
    pub newly_created_present: bool,
    /// Path of `psiNewlyCreated` in `$Recycle.Bin` when available (used by tests for cleanup).
    pub newly_created_path: Option<Vec<u16>>,
}

/// Raw result returned by `recycle_bin_delete_items`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellRecycleResult {
    /// Events reported via `PostDeleteItem` in delivery order.
    pub events: Vec<ShellDeleteEvent>,
    /// Items that could not even be parsed into PIDLs before calling `IFileOperation`.
    pub parse_failures: Vec<(Vec<u16>, u32)>,
    /// True if `GetAnyOperationsAborted` returned TRUE or user cancelled.
    pub aborted: bool,
    /// Overall HRESULT of `PerformOperations` (0 on success).
    pub overall_hr: i32,
}

fn read_shell_item_path(item: &IShellItem) -> Option<Vec<u16>> {
    // SAFETY: `GetDisplayName(SIGDN_FILESYSPATH)` allocates a task-memory UTF-16 string.
    let raw = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.ok()?;
    if raw.0.is_null() {
        return None;
    }
    // Wrap immediately in `Pidl` so `CoTaskMemFree` ALWAYS runs on drop (zero raw frees!).
    // SAFETY: `raw.0` was allocated by `CoTaskMemAlloc` via `IShellItem::GetDisplayName`.
    let _guard = unsafe { Pidl::from_raw(raw.0.cast::<c_void>()) }?;
    let mut len = 0usize;
    // SAFETY: Shell returned a NUL-terminated UTF-16 string owned until `_guard` drops.
    unsafe {
        while *raw.0.add(len) != 0 {
            len += 1;
        }
        Some(std::slice::from_raw_parts(raw.0, len).to_vec())
    }
}

pub type RecycleProgressFn = Box<dyn FnMut(u32, u32) + Send>;

struct OwnedSinkState {
    events: Mutex<Vec<ShellDeleteEvent>>,
    cancel: Arc<AtomicBool>,
    on_progress: Mutex<Option<RecycleProgressFn>>,
}

#[implement(IFileOperationProgressSink, Agile = false)]
struct RecycleProgressSink {
    state: Arc<OwnedSinkState>,
}

impl IFileOperationProgressSink_Impl for RecycleProgressSink_Impl {
    fn StartOperations(&self) -> windows_core::Result<()> {
        if self.state.cancel.load(Ordering::Acquire) {
            return Err(Error::from_hresult(COPYENGINE_E_USER_CANCELLED));
        }
        Ok(())
    }

    fn FinishOperations(&self, _hrresult: HRESULT) -> windows_core::Result<()> {
        Ok(())
    }

    fn PreRenameItem(
        &self,
        _dwflags: u32,
        _psiitem: windows_core::Ref<IShellItem>,
        _psznewname: &PCWSTR,
    ) -> windows_core::Result<()> {
        Ok(())
    }

    fn PostRenameItem(
        &self,
        _dwflags: u32,
        _psiitem: windows_core::Ref<IShellItem>,
        _psznewname: &PCWSTR,
        _hrrename: HRESULT,
        _psinewlycreated: windows_core::Ref<IShellItem>,
    ) -> windows_core::Result<()> {
        Ok(())
    }

    fn PreMoveItem(
        &self,
        _dwflags: u32,
        _psiitem: windows_core::Ref<IShellItem>,
        _psidestinationfolder: windows_core::Ref<IShellItem>,
        _psznewname: &PCWSTR,
    ) -> windows_core::Result<()> {
        Ok(())
    }

    fn PostMoveItem(
        &self,
        _dwflags: u32,
        _psiitem: windows_core::Ref<IShellItem>,
        _psidestinationfolder: windows_core::Ref<IShellItem>,
        _psznewname: &PCWSTR,
        _hrmove: HRESULT,
        _psinewlycreated: windows_core::Ref<IShellItem>,
    ) -> windows_core::Result<()> {
        Ok(())
    }

    fn PreCopyItem(
        &self,
        _dwflags: u32,
        _psiitem: windows_core::Ref<IShellItem>,
        _psidestinationfolder: windows_core::Ref<IShellItem>,
        _psznewname: &PCWSTR,
    ) -> windows_core::Result<()> {
        Ok(())
    }

    fn PostCopyItem(
        &self,
        _dwflags: u32,
        _psiitem: windows_core::Ref<IShellItem>,
        _psidestinationfolder: windows_core::Ref<IShellItem>,
        _psznewname: &PCWSTR,
        _hrcopy: HRESULT,
        _psinewlycreated: windows_core::Ref<IShellItem>,
    ) -> windows_core::Result<()> {
        Ok(())
    }

    fn PreDeleteItem(
        &self,
        _dwflags: u32,
        _psiitem: windows_core::Ref<IShellItem>,
    ) -> windows_core::Result<()> {
        if self.state.cancel.load(Ordering::Acquire) {
            return Err(Error::from_hresult(COPYENGINE_E_USER_CANCELLED));
        }
        Ok(())
    }

    fn PostDeleteItem(
        &self,
        _dwflags: u32,
        psiitem: windows_core::Ref<IShellItem>,
        hrdelete: HRESULT,
        psinewlycreated: windows_core::Ref<IShellItem>,
    ) -> windows_core::Result<()> {
        let item_path = psiitem.as_ref().and_then(read_shell_item_path);
        let newly_created_present = psinewlycreated.is_some();
        let newly_created_path = psinewlycreated.as_ref().and_then(read_shell_item_path);
        self.state
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(ShellDeleteEvent {
                item_path,
                hr: hrdelete.0,
                newly_created_present,
                newly_created_path,
            });
        Ok(())
    }

    fn PreNewItem(
        &self,
        _dwflags: u32,
        _psidestinationfolder: windows_core::Ref<IShellItem>,
        _psznewname: &PCWSTR,
    ) -> windows_core::Result<()> {
        Ok(())
    }

    fn PostNewItem(
        &self,
        _dwflags: u32,
        _psidestinationfolder: windows_core::Ref<IShellItem>,
        _psznewname: &PCWSTR,
        _psztemplatename: &PCWSTR,
        _dwfileattributes: u32,
        _hrnew: HRESULT,
        _psinewitem: windows_core::Ref<IShellItem>,
    ) -> windows_core::Result<()> {
        Ok(())
    }

    fn UpdateProgress(&self, iworktotal: u32, iworksofar: u32) -> windows_core::Result<()> {
        if let Some(cb) = self
            .state
            .on_progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            cb(iworksofar, iworktotal);
        }
        if self.state.cancel.load(Ordering::Acquire) {
            return Err(Error::from_hresult(COPYENGINE_E_USER_CANCELLED));
        }
        Ok(())
    }

    fn ResetTimer(&self) -> windows_core::Result<()> {
        Ok(())
    }

    fn PauseTimer(&self) -> windows_core::Result<()> {
        Ok(())
    }

    fn ResumeTimer(&self) -> windows_core::Result<()> {
        Ok(())
    }
}

/// Executes a single `IFileOperation::DeleteItems` batch on the calling STA thread.
fn run_single_delete_batch(
    owner_hwnd: Option<HWND>,
    batch_paths: &[&WideCString],
    state: &Arc<OwnedSinkState>,
    parse_failures: &mut Vec<(Vec<u16>, u32)>,
) -> Result<(bool, i32), WinError> {
    let mut pidls: Vec<Pidl> = Vec::with_capacity(batch_paths.len());

    for path in batch_paths {
        let mut raw_pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        // SAFETY: `path` is validated NUL-terminated UTF-16; returned PIDL wrapped in `Pidl`.
        let res = unsafe { SHParseDisplayName(path.as_pcwstr(), None, &mut raw_pidl, 0, None) };
        match res {
            Ok(()) => {
                // SAFETY: `SHParseDisplayName` allocated `raw_pidl` with `CoTaskMemAlloc`.
                if let Some(p) = unsafe { Pidl::from_raw(raw_pidl.cast::<c_void>()) } {
                    pidls.push(p);
                } else {
                    parse_failures.push((path.as_slice_without_nul().to_vec(), 2));
                }
            }
            Err(e) => {
                parse_failures.push((
                    path.as_slice_without_nul().to_vec(),
                    WinError::from_windows(&e).code(),
                ));
            }
        }
    }

    if pidls.is_empty() {
        return Ok((state.cancel.load(Ordering::Acquire), 0));
    }

    let (aborted, overall_hr) = {
        // SAFETY: Caller holds `ComInit::sta()` on this thread.
        let op: IFileOperation = unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL) }
            .map_err(|e| WinError::from_windows(&e))?;

        let flags = FOFX_RECYCLEONDELETE | FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING;
        // SAFETY: Valid COM object on its STA thread.
        unsafe { op.SetOperationFlags(flags) }.map_err(|e| WinError::from_windows(&e))?;

        if let Some(hwnd) = owner_hwnd
            && !hwnd.is_invalid()
        {
            // SAFETY: Valid owner window handle.
            let _ = unsafe { op.SetOwnerWindow(hwnd) };
        }

        let sink: IFileOperationProgressSink = RecycleProgressSink {
            state: Arc::clone(state),
        }
        .into();
        // SAFETY: Valid sink interface on same STA thread.
        let cookie = unsafe { op.Advise(&sink) }.map_err(|e| WinError::from_windows(&e))?;

        let raw_ptrs: Vec<*const ITEMIDLIST> = pidls
            .iter()
            .map(|p| p.as_ptr().cast::<ITEMIDLIST>())
            .collect();
        // SAFETY: `raw_ptrs` stay valid while `pidls` is alive.
        let array = unsafe { SHCreateShellItemArrayFromIDLists(&raw_ptrs) }
            .map_err(|e| WinError::from_windows(&e))?;

        // SAFETY: `array` is a valid `IShellItemArray` of items to recycle.
        let queue_res = unsafe { op.DeleteItems(&array) };
        let overall_hr = match queue_res {
            Ok(()) => {
                // SAFETY: Performs the queued delete operations and delivers sink callbacks.
                match unsafe { op.PerformOperations() } {
                    Ok(()) => 0,
                    Err(e) => e.code().0,
                }
            }
            Err(e) => e.code().0,
        };

        // SAFETY: Query whether any operation was aborted by user or cancel.
        let aborted = unsafe { op.GetAnyOperationsAborted() }
            .map(|b| b.as_bool())
            .unwrap_or(false)
            || overall_hr == COPYENGINE_E_USER_CANCELLED.0
            || overall_hr == E_ABORT.0
            || state.cancel.load(Ordering::Acquire);

        // SAFETY: Unadvise our sink before dropping `op`.
        let _ = unsafe { op.Unadvise(cookie) };
        (aborted, overall_hr)
    };

    drop(pidls);
    Ok((aborted, overall_hr))
}

/// Calls `IFileOperation::DeleteItems` with `FOFX_RECYCLEONDELETE | FOF_ALLOWUNDO |
/// FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING` on the calling STA thread (§3.2).
///
/// Files individually larger than their volume's Recycle Bin capacity are sent in separate
/// `IFileOperation::DeleteItems` calls after normal items so Windows Shell does not convert
/// smaller sibling items in the same selection into permanent deletes.
///
/// Caller MUST hold a live `ComInit::sta()` on the current thread. Every COM object and PIDL is
/// dropped before `CoFreeUnusedLibrariesEx` runs.
pub fn recycle_bin_delete_items(
    owner_hwnd_raw: usize,
    plain_paths: &[WideCString],
    cancel: Arc<AtomicBool>,
    on_progress: Option<RecycleProgressFn>,
) -> Result<ShellRecycleResult, WinError> {
    let owner_hwnd = (owner_hwnd_raw != 0).then_some(HWND(owner_hwnd_raw as *mut c_void));
    let mut normal: Vec<&WideCString> = Vec::with_capacity(plain_paths.len());
    let mut oversized: Vec<&WideCString> = Vec::new();
    for p in plain_paths {
        if item_exceeds_recycle_capacity(p) {
            oversized.push(p);
        } else {
            normal.push(p);
        }
    }

    let state = Arc::new(OwnedSinkState {
        events: Mutex::new(Vec::new()),
        cancel: Arc::clone(&cancel),
        on_progress: Mutex::new(on_progress),
    });
    let mut parse_failures = Vec::new();
    let mut aborted = false;
    let mut overall_hr = 0i32;

    if !normal.is_empty() {
        let (a, hr) = run_single_delete_batch(owner_hwnd, &normal, &state, &mut parse_failures)?;
        aborted |= a;
        if hr != 0 {
            overall_hr = hr;
        }
    }
    for big in oversized {
        if aborted || cancel.load(Ordering::Acquire) {
            aborted = true;
            break;
        }
        let (a, hr) = run_single_delete_batch(owner_hwnd, &[big], &state, &mut parse_failures)?;
        aborted |= a;
        if hr != 0 && overall_hr == 0 {
            overall_hr = hr;
        }
    }

    // Unload shell extension DLLs no longer referenced (§3).
    // SAFETY: Caller holds `ComInit::sta()` on this thread.
    unsafe { CoFreeUnusedLibrariesEx(0, None) };

    let events = std::mem::take(&mut *state.events.lock().unwrap_or_else(|e| e.into_inner()));
    Ok(ShellRecycleResult {
        events,
        parse_failures,
        aborted,
        overall_hr,
    })
}

/// Frees unused COM libraries on the current STA thread (called after shell operations).
pub fn free_unused_com_libraries() {
    // SAFETY: Safe to call on any COM-initialized thread.
    unsafe { CoFreeUnusedLibrariesEx(0, None) };
}

// =================================================================================================
// Optional "Windows menu" (IContextMenu3) — docs/architecture.md §3.3
// =================================================================================================

const SHELL_MENU_HOST_CLASS: &str = "QxShellMenuHost";

struct ContextMenuForwarder {
    cm2: Option<IContextMenu2>,
    cm3: Option<IContextMenu3>,
}

extern "system" fn shell_menu_host_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    let ptr = get_window_user_data(hwnd) as *const ContextMenuForwarder;
    if !ptr.is_null()
        && matches!(
            msg,
            WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR
        )
    {
        // SAFETY: `ptr` points to a stack-local `ContextMenuForwarder` alive for the entire
        // duration of `TrackPopupMenuEx` and cleared before `helper_win` is destroyed.
        let fwd = unsafe { &*ptr };
        if let Some(ref cm3) = fwd.cm3 {
            let mut lres = LRESULT(0);
            // SAFETY: Forwarding menu messages to `IContextMenu3` on the same STA thread.
            if unsafe { cm3.HandleMenuMsg2(msg, wp, lp, Some(&mut lres)) }.is_ok() {
                return lres;
            }
        } else if let Some(ref cm2) = fwd.cm2
            && msg != WM_MENUCHAR
        {
            // SAFETY: Forwarding menu messages to `IContextMenu2` on the same STA thread.
            if unsafe { cm2.HandleMenuMsg(msg, wp, lp) }.is_ok() {
                return LRESULT(0);
            }
        }
    }
    // SAFETY: Standard Win32 default message processing.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// Shows the native Windows shell context menu (`IContextMenu` / `IContextMenu3`) for `plain_paths`
/// (all items must share the same parent folder) at `(screen_x, screen_y)` (§3.3).
///
/// Must be called on an STA shell thread (never the UI thread). Uses an unowned `WS_POPUP |
/// WS_EX_TOOLWINDOW` helper window created on the calling STA thread so the shell thread never
/// attaches its input queue to the main UI window. Destroys the popup menu and helper window,
/// drops all COM objects and PIDLs, and calls `CoFreeUnusedLibrariesEx` before returning.
pub fn show_windows_context_menu(
    screen_x: i32,
    screen_y: i32,
    plain_paths: &[WideCString],
) -> Result<bool, WinError> {
    if plain_paths.is_empty() {
        return Ok(false);
    }

    let invoked = {
        let mut pidls: Vec<Pidl> = Vec::with_capacity(plain_paths.len());
        for p in plain_paths {
            let mut raw_pidl: *mut ITEMIDLIST = std::ptr::null_mut();
            // SAFETY: `p` is validated NUL-terminated UTF-16; returned PIDL is wrapped in `Pidl`.
            unsafe { SHParseDisplayName(p.as_pcwstr(), None, &mut raw_pidl, 0, None) }
                .map_err(|e| WinError::from_windows(&e))?;
            // SAFETY: `SHParseDisplayName` allocated `raw_pidl` with `CoTaskMemAlloc`.
            let Some(pidl) = (unsafe { Pidl::from_raw(raw_pidl.cast::<c_void>()) }) else {
                return Ok(false);
            };
            pidls.push(pidl);
        }

        let mut first_child: *mut ITEMIDLIST = std::ptr::null_mut();
        // SAFETY: `pidls[0]` is a valid full PIDL; `first_child` points inside `pidls[0]`.
        let parent_folder: IShellFolder = unsafe {
            SHBindToParent(
                pidls[0].as_ptr().cast::<ITEMIDLIST>(),
                Some(&mut first_child),
            )
        }
        .map_err(|e| WinError::from_windows(&e))?;

        let mut child_ptrs: Vec<*const ITEMIDLIST> = Vec::with_capacity(pidls.len());
        child_ptrs.push(first_child.cast_const());
        for pidl in pidls.iter().skip(1) {
            // SAFETY: `pidl` is a valid full PIDL; `ILFindLastID` returns a pointer inside it.
            let last = unsafe { ILFindLastID(pidl.as_ptr().cast::<ITEMIDLIST>()) };
            if !last.is_null() {
                child_ptrs.push(last.cast_const());
            }
        }

        let class_name = WideCString::new(SHELL_MENU_HOST_CLASS)?;
        register_window_class(
            &class_name,
            Some(shell_menu_host_wndproc),
            Default::default(),
            SharedCursor::arrow()?,
        )?;
        let helper_win = OwnedWindow::create(&WindowSpec {
            ex_style: WS_EX_TOOLWINDOW,
            class_name: &class_name,
            title: WideCStr::empty(),
            style: WS_POPUP,
            x: screen_x,
            y: screen_y,
            width: 0,
            height: 0,
            parent: None,
            child_id: None,
            create_param: None,
        })?;
        let host_hwnd = helper_win.hwnd();

        // SAFETY: `parent_folder` and `child_ptrs` are valid on this STA thread.
        let cm: IContextMenu = unsafe { parent_folder.GetUIObjectOf(host_hwnd, &child_ptrs, None) }
            .map_err(|e| WinError::from_windows(&e))?;
        let cm3 = cm.cast::<IContextMenu3>().ok();
        let cm2 = if cm3.is_none() {
            cm.cast::<IContextMenu2>().ok()
        } else {
            None
        };

        let menu = Menu::new_popup()?;
        const ID_FIRST: u32 = 1;
        const ID_LAST: u32 = 0x7FFF;
        // SAFETY: `menu` is valid; `cm` populates commands in `ID_FIRST..=ID_LAST`.
        let hr = unsafe {
            cm.QueryContextMenu(
                menu.as_raw(),
                0,
                ID_FIRST,
                ID_LAST,
                CMF_NORMAL | CMF_EXPLORE,
            )
        };
        if hr.is_err() {
            return Err(WinError(hr.0 as u32));
        }

        let fwd = ContextMenuForwarder { cm2, cm3 };
        // Guard unconditionally clears `GWLP_USERDATA` before `fwd` drops.
        struct UserDataGuard(HWND);
        impl Drop for UserDataGuard {
            fn drop(&mut self) {
                // SAFETY: Clears pointer before `ContextMenuForwarder` leaves scope.
                unsafe {
                    let _ = SetWindowLongPtrW(self.0, GWLP_USERDATA, 0);
                }
            }
        }
        // SAFETY: `helper_win` is owned by us on this thread; `fwd` outlives `TrackPopupMenuEx`.
        unsafe {
            let _ = SetWindowLongPtrW(
                host_hwnd,
                GWLP_USERDATA,
                (&fwd as *const ContextMenuForwarder) as isize,
            );
        }
        let _ud_guard = UserDataGuard(host_hwnd);

        // SAFETY: Bring our STA-owned host window to foreground so menu dismisses cleanly on
        // outside clicks without attaching to the main UI thread's input queue.
        unsafe {
            let _ = SetForegroundWindow(host_hwnd);
        }
        // SAFETY: `menu` and `host_hwnd` are valid; `TPM_RETURNCMD` returns selected ID.
        let chosen = unsafe {
            TrackPopupMenuEx(
                menu.as_raw(),
                (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
                screen_x,
                screen_y,
                host_hwnd,
                None,
            )
        };
        // SAFETY: Standard Win32 post-menu message flush on our own helper window.
        unsafe {
            let _ = PostMessageW(Some(host_hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        }
        drop(_ud_guard);
        drop(fwd);

        let cmd = chosen.0 as u32;
        if (ID_FIRST..=ID_LAST).contains(&cmd) {
            let offset = (cmd - ID_FIRST) as usize;
            let ici = CMINVOKECOMMANDINFOEX {
                cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                fMask: SEE_MASK_UNICODE | CMIC_MASK_PTINVOKE,
                hwnd: host_hwnd,
                lpVerb: PCSTR(offset as *const u8),
                lpVerbW: PCWSTR(offset as *const u16),
                nShow: SW_SHOWNORMAL.0,
                ptInvoke: POINT {
                    x: screen_x,
                    y: screen_y,
                },
                ..Default::default()
            };
            // SAFETY: `ici` is a properly sized `CMINVOKECOMMANDINFOEX` passed via base pointer.
            unsafe {
                cm.InvokeCommand(
                    (&ici as *const CMINVOKECOMMANDINFOEX).cast::<CMINVOKECOMMANDINFO>(),
                )
            }
            .map_err(|e| WinError::from_windows(&e))?;
            true
        } else {
            false
        }
    };

    // Menu, helper window, PIDLs, IShellFolder, and IContextMenu* have all dropped above.
    free_unused_com_libraries();
    Ok(invoked)
}

/// Test-only helper: permanently deletes a recycled `$R...` item (and its paired `$I...` metadata
/// file in `$Recycle.Bin`) created during an integration test so tests leave the Recycle Bin clean.
#[cfg(any(test, feature = "test-helpers"))]
pub fn cleanup_recycled_test_item(recycled_r_path: &[u16]) {
    let delete_one = |wide: &[u16]| {
        let mut ext = Vec::with_capacity(4 + wide.len());
        let prefix = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
        if !wide.starts_with(&prefix) {
            ext.extend_from_slice(&prefix);
        }
        ext.extend_from_slice(wide);
        if let Ok(cstr) = WideCString::from_utf16(&ext)
            && let Ok(h) = crate::file_ops::open_root_no_follow(
                &cstr,
                crate::file_ops::OpenAccess::FileDeleteOnly,
                crate::file_ops::ShareMode::All,
                false,
            )
        {
            let _ = crate::file_ops::delete_by_handle_posix(&h);
        }
    };

    delete_one(recycled_r_path);
    // Find the matching `$I...` metadata file (`$Rxxxxxx.ext` -> `$Ixxxxxx.ext`).
    if let Some(slash) = recycled_r_path.iter().rposition(|&c| c == b'\\' as u16) {
        let leaf = &recycled_r_path[slash + 1..];
        if leaf.len() >= 2
            && leaf[0] == b'$' as u16
            && (leaf[1] == b'R' as u16 || leaf[1] == b'r' as u16)
        {
            let mut i_path = recycled_r_path.to_vec();
            i_path[slash + 2] = b'I' as u16;
            delete_one(&i_path);
        }
    }
}

/// Test-only helper: background thread that watches for Windows Shell's permanent-delete
/// confirmation dialog (`OperationStatusWindow` or classic `#32770` owned by our process) and
/// invokes its locale-independent "Yes" button via UI Automation (`eltInterruptYesBtn` / `IDYES`),
/// used by the Recycle Bin nuke warning integration test (§3.2).
#[cfg(any(test, feature = "test-helpers"))]
pub struct NukeDialogAutoClicker {
    stop: std::sync::Arc<AtomicBool>,
    clicked: std::sync::Arc<AtomicBool>,
    thread: Option<crate::OwnedThread>,
}

#[cfg(any(test, feature = "test-helpers"))]
impl NukeDialogAutoClicker {
    pub fn start() -> Result<Self, WinError> {
        use windows::Win32::System::Variant::VARIANT;
        use windows::Win32::UI::Accessibility::{
            CUIAutomation, IUIAutomation, IUIAutomationInvokePattern, TreeScope_Descendants,
            UIA_AutomationIdPropertyId, UIA_InvokePatternId,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            BM_CLICK, EnumWindows, GetClassNameW, GetDlgItem, GetWindowThreadProcessId, IDYES,
            IsWindowVisible, PostMessageW,
        };
        use windows::core::{BOOL, BSTR};

        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let clicked = std::sync::Arc::new(AtomicBool::new(false));
        let stop_c = std::sync::Arc::clone(&stop);
        let clicked_c = std::sync::Arc::clone(&clicked);
        let my_pid = std::process::id();

        struct SearchCtx {
            pid: u32,
            dialogs: Vec<HWND>,
        }

        unsafe extern "system" fn enum_proc(hwnd: HWND, lp: LPARAM) -> BOOL {
            let ctx = unsafe { &mut *(lp.0 as *mut SearchCtx) };
            let mut wpid = 0u32;
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut wpid));
            }
            if wpid != ctx.pid || !unsafe { IsWindowVisible(hwnd) }.as_bool() {
                return BOOL(1);
            }
            let mut cls = [0u16; 64];
            let len = unsafe { GetClassNameW(hwnd, &mut cls) } as usize;
            if len > 0 {
                let name = String::from_utf16_lossy(&cls[..len]);
                if name == "OperationStatusWindow" || name == "#32770" {
                    ctx.dialogs.push(hwnd);
                }
            }
            BOOL(1)
        }

        fn invoke_uia_button(uia: &IUIAutomation, hwnd: HWND, automation_id: &str) -> bool {
            // SAFETY: `uia` is valid on this MTA thread and `hwnd` is a live window of our PID.
            let Ok(root) = (unsafe { uia.ElementFromHandle(hwnd) }) else {
                return false;
            };
            let val = VARIANT::from(BSTR::from(automation_id));
            // SAFETY: Valid property ID and BSTR VARIANT.
            let Ok(cond) =
                (unsafe { uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &val) })
            else {
                return false;
            };
            // SAFETY: Synchronous UIA descendant lookup.
            let Ok(btn) = (unsafe { root.FindFirst(TreeScope_Descendants, &cond) }) else {
                return false;
            };
            if unsafe { btn.CurrentIsEnabled() }.map(|b| b.as_bool()) != Ok(true) {
                return false;
            }
            // SAFETY: Requesting `IUIAutomationInvokePattern` on a Button element.
            let Ok(inv) = (unsafe {
                btn.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            }) else {
                return false;
            };
            // SAFETY: Invokes the confirmation button.
            unsafe { inv.Invoke() }.is_ok()
        }

        let thread = crate::OwnedThread::spawn("qx-nuke-click", move || {
            let _com = crate::ComInit::mta();
            // SAFETY: COM MTA initialized above; dropped before `_com` drops.
            let uia: Option<IUIAutomation> =
                unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_ALL) }.ok();

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while !stop_c.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                let mut ctx = SearchCtx {
                    pid: my_pid,
                    dialogs: Vec::new(),
                };
                // SAFETY: `ctx` lives on stack for synchronous `EnumWindows`.
                let _ = unsafe {
                    EnumWindows(
                        Some(enum_proc),
                        LPARAM((&mut ctx as *mut SearchCtx) as isize),
                    )
                };
                let mut invoked = false;
                for dlg in ctx.dialogs {
                    if let Some(ref u) = uia
                        && (invoke_uia_button(u, dlg, "eltInterruptYesBtn")
                            || invoke_uia_button(u, dlg, "6"))
                    {
                        clicked_c.store(true, Ordering::Release);
                        invoked = true;
                        break;
                    }
                    // Classic Win32 `#32770` fallback if UIA is unavailable.
                    // SAFETY: `dlg` belongs to our process.
                    if let Ok(btn) = unsafe { GetDlgItem(Some(dlg), IDYES.0) }
                        && !btn.is_invalid()
                    {
                        let _ = unsafe { PostMessageW(Some(btn), BM_CLICK, WPARAM(0), LPARAM(0)) };
                        clicked_c.store(true, Ordering::Release);
                        invoked = true;
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(if invoked {
                    50
                } else {
                    20
                }));
            }
            drop(uia);
        })
        .map_err(|_| WinError(1))?;

        Ok(Self {
            stop,
            clicked,
            thread: Some(thread),
        })
    }

    pub fn clicked_dialog(&self) -> bool {
        self.clicked.load(Ordering::Acquire)
    }
}

#[cfg(any(test, feature = "test-helpers"))]
impl Drop for NukeDialogAutoClicker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

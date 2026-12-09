//! Windows shell file operations: Recycle Bin (`IFileOperation::DeleteItems` with
//! `IFileOperationProgressSink`) and optional Windows context menu (`IContextMenu3`), per
//! docs/architecture.md §3.2 and §3.3.
//!
//! All COM objects are scoped to the calling STA thread, never stored in any `static`, and
//! followed by `CoFreeUnusedLibrariesEx` once dropped. Every PIDL and menu is RAII-wrapped.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{E_ABORT, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumeNameForVolumeMountPointW};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoFreeUnusedLibrariesEx};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    CMF_EXPLORE, CMF_NORMAL, CMIC_MASK_PTINVOKE, CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX,
    FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOFX_RECYCLEONDELETE, FileOperation,
    IContextMenu, IContextMenu2, IContextMenu3, IFileOperation, IFileOperationProgressSink,
    IFileOperationProgressSink_Impl, ILFindLastID, IShellFolder, IShellItem, SEE_MASK_UNICODE,
    SHBindToParent, SHCreateItemFromIDList, SHCreateShellItemArrayFromIDLists, SHParseDisplayName,
    SHQUERYRBINFO, SHQueryRecycleBinW, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GWLP_USERDATA, PostMessageW, SW_SHOWNORMAL, SetForegroundWindow,
    SetWindowLongPtrW, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_DRAWITEM,
    WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR, WM_NULL, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{Error, HRESULT, Interface, PCSTR, PCWSTR, implement};

use crate::file_ops::{
    OpenAccess, ShareMode, create_hard_link_by_handle, delete_by_handle_posix,
    open_relative_existing, query_attribute_tag, query_file_identity, query_file_size,
    query_is_deleted, rename_by_handle_relative,
};
use crate::fs::final_path_of;
use crate::text::equals_ignore_case;
use crate::user::{SharedCursor, WindowSpec, get_window_user_data, register_window_class};
use crate::{Menu, OwnedWindow, Pidl, WideCStr, WideCString, WinError, WinHandle};

/// `COPYENGINE_E_USER_CANCELLED` (`0x80270000`) — standard abort HRESULT for `IFileOperation`.
const COPYENGINE_E_USER_CANCELLED: HRESULT = HRESULT(0x8027_0000u32 as i32);
/// `COPYENGINE_S_PENDING` (`0x0027000B`): the item will be processed later in the same operation.
const COPYENGINE_S_PENDING: HRESULT = HRESULT(0x0027_000B);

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

/// Verified Recycle Bin target bound to an open handle (read + delete sharing, no write sharing)
/// that stays open through the shell's delete: the object can only leave by being moved or
/// deleted, and `PostDeleteItem` checks through this handle that the object the shell recycled or
/// deleted is this one.
pub struct PinnedRecycleItem {
    /// Verified plain shell path (`X:\...\leaf`) constructed from the pinned parent's final path.
    pub plain_path: WideCString,
    /// Open handle bound to the verified object for the whole shell operation.
    pub item_handle: WinHandle,
    /// The verified parent folder, held for the whole shell operation.
    pub parent_handle: WinHandle,
    /// Expected `(volume_serial, file_id)` of the target item.
    pub expected_item_id: (u64, [u8; 16]),
    /// Expected directory flag of the target item.
    pub expected_is_dir: bool,
    /// Expected name-surrogate reparse flag of the target item.
    pub expected_is_surrogate: bool,
}

fn strip_extended_prefix(path: &[u16]) -> &[u16] {
    if path.len() >= 4
        && path[0] == b'\\' as u16
        && path[1] == b'\\' as u16
        && path[2] == b'?' as u16
        && path[3] == b'\\' as u16
    {
        &path[4..]
    } else {
        path
    }
}

fn verify_pinned_handle(
    handle: &WinHandle,
    expected_plain: &[u16],
    expected_item_id: (u64, [u8; 16]),
    expected_is_dir: bool,
    expected_is_surrogate: bool,
) -> bool {
    let Ok(id) = query_file_identity(handle) else {
        return false;
    };
    if (id.volume_serial, id.file_id) != expected_item_id {
        return false;
    }
    let Ok(tag) = query_attribute_tag(handle) else {
        return false;
    };
    if tag.is_dir() != expected_is_dir
        || tag.reparse_kind().is_name_surrogate() != expected_is_surrogate
    {
        return false;
    }
    let Ok(final_p) = final_path_of(handle) else {
        return false;
    };
    equals_ignore_case(strip_extended_prefix(&final_p), expected_plain)
}

fn item_exceeds_recycle_capacity(item: &PinnedRecycleItem) -> bool {
    if item.expected_is_dir || item.expected_is_surrogate {
        return false;
    }
    let slice = item.plain_path.as_slice_without_nul();
    if slice.len() < 3 || slice[1] != b':' as u16 || slice[2] != b'\\' as u16 {
        return false;
    }
    let Ok(file_size) = query_file_size(&item.item_handle) else {
        return false;
    };
    let Ok(root) = WideCString::from_utf16(&[slice[0], b':' as u16, b'\\' as u16]) else {
        return false;
    };
    exceeds_recycle_capacity(&root, file_size)
}

/// True when a file of `size` bytes is larger than the Recycle Bin of drive `root` (`X:\`) can
/// hold, so the shell would delete it permanently instead of recycling it. An estimate: if the
/// shell still decides to delete a file, its keep link preserves it (`settle_keep_links`).
pub fn exceeds_recycle_capacity(root: &WideCStr, size: u64) -> bool {
    volume_recycle_capacity_bytes(root).is_some_and(|cap| size > cap)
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

/// What happened to an item that was replaced after `PreDeleteItem` approved it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplacedRecycleItem {
    /// Path the user selected.
    pub path: Vec<u16>,
    /// Where the shell put the object it took (the replacement), if it was recycled; `None`
    /// means the replacement was deleted permanently.
    pub recycled_as: Option<Vec<u16>>,
    /// Where the verified original is now, read through the pinned handle (`None` if unknown).
    pub original_now_at: Option<Vec<u16>>,
}

/// Raw result returned by `recycle_bin_delete_items`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellRecycleResult {
    /// Events reported via `PostDeleteItem` in delivery order.
    pub events: Vec<ShellDeleteEvent>,
    /// Items that could not even be parsed into PIDLs before calling `IFileOperation`.
    pub parse_failures: Vec<(Vec<u16>, u32)>,
    /// Items skipped or aborted because their pinned handle or shell path did not match the
    /// verified identity right before shell handoff / deletion.
    pub identity_mismatches: Vec<Vec<u16>>,
    /// Items the shell reported as deleted although the pinned object was not the one it moved
    /// to the Recycle Bin or deleted (it was replaced after `PreDeleteItem`).
    pub replaced_after_check: Vec<ReplacedRecycleItem>,
    /// Items the shell did not recycle and that were left as they were instead of deleted
    /// permanently: a file restored from its keep link (or one that could not get a keep link),
    /// or a folder whose permanent-delete walk `PreDeleteItem` refused.
    pub refused_not_recyclable: Vec<Vec<u16>>,
    /// Items whose outcome cannot be known (for example, the object the shell acted on could not
    /// be compared with the selected one). Never counted as recycled or deleted.
    pub uncertain: Vec<Vec<u16>>,
    /// Full paths of temporary keep links that could not be removed although the selected file
    /// was confirmed elsewhere (same file ID): each is a spare second name of that file.
    pub guards_left: Vec<Vec<u16>>,
    /// Keep links (same file ID) that could not be renamed back to the selected name: each may
    /// now be the only name of the selected file.
    pub guards_only_copy: Vec<Vec<u16>>,
    /// Keep-link names that could not be opened or no longer hold the selected file: what is at
    /// each is unverified.
    pub unverified_names: Vec<Vec<u16>>,
    /// True if `GetAnyOperationsAborted` returned TRUE or user cancelled.
    pub aborted: bool,
    /// Overall HRESULT of `PerformOperations` (0 on success).
    pub overall_hr: i32,
    /// A shell call that could not be set up; the fields above still hold the earlier batches.
    pub setup_error: Option<WinError>,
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

struct PinnedSlot {
    plain_path: Vec<u16>,
    item_handle: WinHandle,
    parent_handle: WinHandle,
    leaf: Vec<u16>,
    /// Temporary second name of a non-directory item for the shell call (`settle_keep_links`).
    keep_link: Option<Vec<u16>>,
    expected_item_id: (u64, [u8; 16]),
    expected_is_dir: bool,
    expected_is_surrogate: bool,
    /// `PreDeleteItem` cleared the shell to delete it: it must end with one outcome.
    approved: bool,
}

#[cfg(test)]
type AfterPreDeleteHook = Box<dyn Fn(&[u16]) + Send + Sync>;
#[cfg(test)]
type FailSetupHook = Box<dyn Fn() -> bool + Send + Sync>;

/// Test-only hooks into a shell recycle call.
#[cfg(test)]
#[derive(Default)]
struct SinkTestHooks {
    /// Runs after `PreDeleteItem` approved a path.
    after_pre_delete: Option<AfterPreDeleteHook>,
    /// Runs after the shell call, right before the keep links are settled.
    before_settle: Option<AfterPreDeleteHook>,
    /// Returning true fails a batch's shell setup.
    fail_setup: Option<FailSetupHook>,
}

struct OwnedSinkState {
    events: Mutex<Vec<ShellDeleteEvent>>,
    identity_mismatches: Mutex<Vec<Vec<u16>>>,
    replaced_after_check: Mutex<Vec<ReplacedRecycleItem>>,
    refused_not_recyclable: Mutex<Vec<Vec<u16>>>,
    uncertain: Mutex<Vec<Vec<u16>>>,
    guards_left: Mutex<Vec<Vec<u16>>>,
    guards_only_copy: Mutex<Vec<Vec<u16>>>,
    unverified_names: Mutex<Vec<Vec<u16>>>,
    pinned: Mutex<Vec<PinnedSlot>>,
    #[cfg(test)]
    hooks: SinkTestHooks,
    cancel: Arc<AtomicBool>,
    on_progress: Mutex<Option<RecycleProgressFn>>,
}

impl OwnedSinkState {
    fn new(
        cancel: Arc<AtomicBool>,
        on_progress: Option<RecycleProgressFn>,
        #[cfg(test)] hooks: SinkTestHooks,
    ) -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            identity_mismatches: Mutex::new(Vec::new()),
            replaced_after_check: Mutex::new(Vec::new()),
            refused_not_recyclable: Mutex::new(Vec::new()),
            uncertain: Mutex::new(Vec::new()),
            guards_left: Mutex::new(Vec::new()),
            guards_only_copy: Mutex::new(Vec::new()),
            unverified_names: Mutex::new(Vec::new()),
            pinned: Mutex::new(Vec::new()),
            #[cfg(test)]
            hooks,
            cancel,
            on_progress: Mutex::new(on_progress),
        }
    }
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
        psiitem: windows_core::Ref<IShellItem>,
    ) -> windows_core::Result<()> {
        if self.state.cancel.load(Ordering::Acquire) {
            return Err(Error::from_hresult(COPYENGINE_E_USER_CANCELLED));
        }
        let Some(raw_path) = psiitem.as_ref().and_then(read_shell_item_path) else {
            return Err(Error::from_hresult(COPYENGINE_E_USER_CANCELLED));
        };
        let norm_path = strip_extended_prefix(&raw_path);

        let mut pinned = self.state.pinned.lock().unwrap_or_else(|e| e.into_inner());
        let verify = |slot: &PinnedSlot| {
            verify_pinned_handle(
                &slot.item_handle,
                &slot.plain_path,
                slot.expected_item_id,
                slot.expected_is_dir,
                slot.expected_is_surrogate,
            )
        };
        // The shell walks a folder's children only when it deletes the folder permanently
        // (recycling moves it as one item): refuse, so nothing of it is deleted.
        if let Some(dir) = pinned.iter().find(|s| {
            s.expected_is_dir
                && norm_path.len() > s.plain_path.len()
                && equals_ignore_case(&norm_path[..s.plain_path.len()], &s.plain_path)
                && norm_path[s.plain_path.len()] == b'\\' as u16
        }) {
            let mut refused = self
                .state
                .refused_not_recyclable
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !refused.iter().any(|r| r == &dir.plain_path) {
                refused.push(dir.plain_path.clone());
            }
            return Err(Error::from_hresult(COPYENGINE_E_USER_CANCELLED));
        }
        let ok = match pinned
            .iter_mut()
            .find(|s| equals_ignore_case(&s.plain_path, norm_path))
        {
            Some(slot) if verify(slot) => {
                slot.approved = true;
                true
            }
            _ => false,
        };
        drop(pinned);
        if !ok {
            self.state
                .identity_mismatches
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(raw_path);
            return Err(Error::from_hresult(COPYENGINE_E_USER_CANCELLED));
        }
        #[cfg(test)]
        if let Some(ref hook) = self.state.hooks.after_pre_delete {
            hook(norm_path);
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
        // The shell retries an item it reported as pending (our pin was still open on its first
        // attempt); only the final outcome counts.
        if hrdelete == COPYENGINE_S_PENDING {
            return Ok(());
        }
        let item_path = psiitem.as_ref().and_then(read_shell_item_path);
        // Refused in `PreDeleteItem`: already reported, nothing happened to it.
        if hrdelete.0 < 0
            && let Some(ref ip) = item_path
            && self
                .state
                .refused_not_recyclable
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|r| r == ip)
        {
            return Ok(());
        }
        let newly_created_present = psinewlycreated.is_some();
        let newly_created_path = psinewlycreated.as_ref().and_then(read_shell_item_path);
        // Only a callback naming a pinned item counts. Anything else (an unreadable path, a name
        // we did not submit) says nothing about our items; `settle_keep_links` reports an item
        // left without an outcome as unknown.
        let Some(ip) = item_path else {
            return Ok(());
        };
        let pinned = self.state.pinned.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = pinned
            .iter()
            .find(|s| equals_ignore_case(&s.plain_path, strip_extended_prefix(&ip)))
        else {
            return Ok(());
        };
        // Check through the pinned handle that the object the shell acted on is ours: a recycled
        // item must now live at the new Recycle Bin path, a deleted one must be gone. When that
        // cannot be read, the outcome is reported as uncertain, never as recycled or deleted.
        if hrdelete.0 >= 0 {
            let original_now_at = || match query_is_deleted(&slot.item_handle) {
                Ok(false) => final_path_of(&slot.item_handle)
                    .ok()
                    .map(|p| strip_extended_prefix(&p).to_vec()),
                _ => None,
            };
            // `Some(true)`: ours; `Some(false)`: another object; `None`: unknown.
            let ours = match newly_created_path {
                // A file with a keep link is not gone; `settle_keep_links` decides.
                _ if !newly_created_present && slot.keep_link.is_some() => Some(true),
                Some(ref np) => final_path_of(&slot.item_handle).ok().map(|fp| {
                    equals_ignore_case(strip_extended_prefix(&fp), strip_extended_prefix(np))
                }),
                None if newly_created_present => None,
                None => query_is_deleted(&slot.item_handle).ok(),
            };
            match ours {
                Some(true) => {}
                Some(false) => self
                    .state
                    .replaced_after_check
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(ReplacedRecycleItem {
                        path: ip.clone(),
                        recycled_as: newly_created_path.clone(),
                        original_now_at: original_now_at(),
                    }),
                None => {
                    self.state
                        .uncertain
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(ip.clone());
                    return Ok(());
                }
            }
        }
        drop(pinned);
        self.state
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(ShellDeleteEvent {
                item_path: Some(ip),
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
    batch: Vec<PinnedRecycleItem>,
    state: &Arc<OwnedSinkState>,
    parse_failures: &mut Vec<(Vec<u16>, u32)>,
) -> Result<(bool, i32), WinError> {
    if state.cancel.load(Ordering::Acquire) {
        return Ok((true, 0));
    }
    let mut pidls: Vec<Pidl> = Vec::with_capacity(batch.len());
    let mut slots: Vec<PinnedSlot> = Vec::with_capacity(batch.len());

    for item in batch {
        if state.cancel.load(Ordering::Acquire) {
            break;
        }
        let plain_slice = item.plain_path.as_slice_without_nul();
        if !verify_pinned_handle(
            &item.item_handle,
            plain_slice,
            item.expected_item_id,
            item.expected_is_dir,
            item.expected_is_surrogate,
        ) {
            state
                .identity_mismatches
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(plain_slice.to_vec());
            continue;
        }

        let mut raw_pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        // SAFETY: `item.plain_path` is validated NUL-terminated UTF-16; returned PIDL wrapped in
        // `Pidl`. `item.item_handle` stays open (no write sharing) across parse and delete.
        let res = unsafe {
            SHParseDisplayName(item.plain_path.as_pcwstr(), None, &mut raw_pidl, 0, None)
        };
        match res {
            Ok(()) => {
                // SAFETY: `SHParseDisplayName` allocated `raw_pidl` with `CoTaskMemAlloc`.
                if let Some(p) = unsafe { Pidl::from_raw(raw_pidl.cast::<c_void>()) } {
                    // Verify the parsed PIDL resolves to the exact verified path before queueing.
                    // SAFETY: `p` is a valid full PIDL alive for the duration of this call.
                    let parsed_item: Option<IShellItem> =
                        unsafe { SHCreateItemFromIDList(p.as_ptr().cast::<ITEMIDLIST>()) }.ok();
                    let parsed_matches = parsed_item
                        .as_ref()
                        .and_then(read_shell_item_path)
                        .is_some_and(|sp| {
                            equals_ignore_case(strip_extended_prefix(&sp), plain_slice)
                        })
                        && verify_pinned_handle(
                            &item.item_handle,
                            plain_slice,
                            item.expected_item_id,
                            item.expected_is_dir,
                            item.expected_is_surrogate,
                        );
                    if !parsed_matches {
                        state
                            .identity_mismatches
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(plain_slice.to_vec());
                        continue;
                    }
                    let leaf = plain_slice
                        .rsplit(|&c| c == b'\\' as u16)
                        .next()
                        .unwrap_or_default()
                        .to_vec();
                    // A file gets a second name first: if the shell deletes the selected name
                    // instead of recycling it, the data is still there (see `settle_keep_links`).
                    // A file that cannot get one is not handed to the shell at all.
                    let keep_link = if item.expected_is_dir {
                        None
                    } else {
                        let name = keep_link_name();
                        if create_hard_link_by_handle(&item.item_handle, &item.parent_handle, &name)
                            .is_err()
                        {
                            state
                                .refused_not_recyclable
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(plain_slice.to_vec());
                            continue;
                        }
                        Some(name)
                    };
                    pidls.push(p);
                    slots.push(PinnedSlot {
                        plain_path: plain_slice.to_vec(),
                        item_handle: item.item_handle,
                        parent_handle: item.parent_handle,
                        leaf,
                        keep_link,
                        expected_item_id: item.expected_item_id,
                        expected_is_dir: item.expected_is_dir,
                        expected_is_surrogate: item.expected_is_surrogate,
                        approved: false,
                    });
                } else {
                    parse_failures.push((plain_slice.to_vec(), 2));
                }
            }
            Err(e) => {
                parse_failures.push((plain_slice.to_vec(), WinError::from_windows(&e).code()));
            }
        }
    }

    // From here on the slots (and the keep links they own) always go through
    // `settle_keep_links`, whatever happens to the shell call.
    *state.pinned.lock().unwrap_or_else(|e| e.into_inner()) = slots;

    let batch_result = (|| -> Result<(bool, i32), WinError> {
        if pidls.is_empty() || state.cancel.load(Ordering::Acquire) {
            return Ok((state.cancel.load(Ordering::Acquire), 0));
        }
        #[cfg(test)]
        if state.hooks.fail_setup.as_ref().is_some_and(|f| f()) {
            return Err(WinError(0x8000_4005)); // E_FAIL
        }
        // SAFETY: Caller holds `ComInit::sta()` on this thread.
        let op: IFileOperation = unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL) }
            .map_err(|e| WinError::from_windows(&e))?;

        // No `FOF_WANTNUKEWARNING`: the shell never offers a permanent delete. If it does one
        // anyway, a file survives under its keep link and a folder walk is refused;
        // `FOF_NOERRORUI` keeps errors in the report instead of shell dialogs.
        let flags = FOFX_RECYCLEONDELETE | FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI;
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
        let overall_hr = if state.cancel.load(Ordering::Acquire) {
            COPYENGINE_E_USER_CANCELLED.0
        } else {
            match queue_res {
                Ok(()) => {
                    // SAFETY: Performs the queued delete operations and delivers sink callbacks.
                    match unsafe { op.PerformOperations() } {
                        Ok(()) => 0,
                        Err(e) => e.code().0,
                    }
                }
                Err(e) => e.code().0,
            }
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
        Ok((aborted, overall_hr))
    })();

    settle_keep_links(state);
    state
        .pinned
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    drop(pidls);
    batch_result
}

fn keep_link_name() -> Vec<u16> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("~qx-keep-{}-{n}.tmp", std::process::id())
        .encode_utf16()
        .collect()
}

/// After the shell call, settles each file's keep link. The keep link is removed only when the
/// selected name still holds the file (same file ID) or the file was really recycled (the
/// pinned handle now lives at the Recycle Bin path the shell reported). Otherwise the keep link
/// is renamed back to the selected name. A keep link that cannot be removed (`guards_left`) or
/// renamed back (`guards_only_copy`) stays and is reported; a keep name that cannot be opened or
/// holds another object is reported as unverified (`unverified_names`). None is ever the reason
/// a last copy is dropped. Last, every item `PreDeleteItem` approved that has no confirmed
/// outcome is reported once as unknown.
fn settle_keep_links(state: &OwnedSinkState) {
    #[cfg(test)]
    if let Some(ref hook) = state.hooks.before_settle {
        hook(&[]);
    }
    fn lock(m: &Mutex<Vec<Vec<u16>>>) -> std::sync::MutexGuard<'_, Vec<Vec<u16>>> {
        m.lock().unwrap_or_else(|e| e.into_inner())
    }
    let names = |p: &[u16], plain: &[u16]| equals_ignore_case(strip_extended_prefix(p), plain);
    // The shell's callbacks for this item are dropped; it is counted once, as unknown.
    let mark_unknown = |plain: &[u16]| {
        state
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|e| !e.item_path.as_deref().is_some_and(|p| names(p, plain)));
        let mut u = lock(&state.uncertain);
        if !u.iter().any(|p| names(p, plain)) {
            u.push(plain.to_vec());
        }
    };
    let pinned = state.pinned.lock().unwrap_or_else(|e| e.into_inner());
    for slot in pinned.iter() {
        let Some(ref keep) = slot.keep_link else {
            continue;
        };
        let dir_len = slot.plain_path.len() - slot.leaf.len();
        let keep_full = [&slot.plain_path[..dir_len], keep.as_slice()].concat();
        let is_ours = |h: &WinHandle| {
            query_file_identity(h)
                .is_ok_and(|id| (id.volume_serial, id.file_id) == slot.expected_item_id)
        };
        let selected_ours = open_relative_existing(
            &slot.parent_handle,
            &slot.leaf,
            OpenAccess::ReparseRead,
            ShareMode::All,
            false,
        )
        .is_ok_and(|h| is_ours(&h));
        let recycled_ours = state
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|e| {
                e.hr >= 0
                    && e.item_path
                        .as_deref()
                        .is_some_and(|p| names(p, &slot.plain_path))
                    && e.newly_created_path.as_deref().is_some_and(|np| {
                        final_path_of(&slot.item_handle).is_ok_and(|fp| {
                            equals_ignore_case(
                                strip_extended_prefix(&fp),
                                strip_extended_prefix(np),
                            )
                        })
                    })
            });
        let is_replaced = || {
            state
                .replaced_after_check
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|r| names(&r.path, &slot.plain_path))
        };
        // The identity is read on the handle that would remove or rename the keep link. Only if
        // that open fails (another holder's sharing) is it read through an attributes-only open.
        let keep_h = open_relative_existing(
            &slot.parent_handle,
            keep,
            OpenAccess::FileDeleteOnly,
            ShareMode::All,
            false,
        )
        .ok();
        let keep_verified = match keep_h {
            Some(ref h) => is_ours(h),
            None => open_relative_existing(
                &slot.parent_handle,
                keep,
                OpenAccess::ReparseRead,
                ShareMode::All,
                false,
            )
            .is_ok_and(|h| is_ours(&h)),
        };
        if !keep_verified {
            // Not openable, or the keep name holds something else now: not ours to touch, and
            // nothing confirms where the file is unless the selected name or the bin holds it.
            lock(&state.unverified_names).push(keep_full);
            if !selected_ours && !recycled_ours && !is_replaced() {
                mark_unknown(&slot.plain_path);
            }
            continue;
        }
        if selected_ours || recycled_ours {
            if !keep_h.is_some_and(|h| delete_by_handle_posix(&h).is_ok()) {
                lock(&state.guards_left).push(keep_full);
            }
            continue;
        }

        // The selected name no longer holds the file and it was not recycled: put it back.
        let restored = keep_h.is_some_and(|h| {
            rename_by_handle_relative(&h, &slot.parent_handle, &slot.leaf, false, false).is_ok()
        });
        if !restored {
            // The keep link may now be the file's only name.
            lock(&state.guards_only_copy).push(keep_full.clone());
        }
        let mut replaced = state
            .replaced_after_check
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(r) = replaced
            .iter_mut()
            .find(|r| names(&r.path, &slot.plain_path))
        {
            // The shell took another object at that name (already reported as replaced).
            if r.original_now_at.is_none() {
                r.original_now_at = Some(if restored {
                    slot.plain_path.clone()
                } else {
                    keep_full.clone()
                });
            }
            continue;
        }
        drop(replaced);
        if restored {
            // The shell's callbacks for the selected name described a delete that did not stick.
            state
                .events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|e| {
                    !e.item_path
                        .as_deref()
                        .is_some_and(|p| names(p, &slot.plain_path))
                });
            // Confirmed left as it was: this replaces an earlier "unknown" for the item.
            lock(&state.uncertain).retain(|p| !names(p, &slot.plain_path));
            lock(&state.refused_not_recyclable).push(slot.plain_path.clone());
        } else {
            // The data is safe under the keep link, but the selected name is gone.
            mark_unknown(&slot.plain_path);
        }
    }

    for slot in pinned.iter().filter(|s| s.approved) {
        let has = |m: &Mutex<Vec<Vec<u16>>>| lock(m).iter().any(|p| names(p, &slot.plain_path));
        let has_outcome = state
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|e| {
                e.item_path
                    .as_deref()
                    .is_some_and(|p| names(p, &slot.plain_path))
            })
            || state
                .replaced_after_check
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|r| names(&r.path, &slot.plain_path))
            || has(&state.refused_not_recyclable)
            || has(&state.uncertain)
            || has(&state.identity_mismatches);
        if !has_outcome {
            lock(&state.uncertain).push(slot.plain_path.clone());
        }
    }
}

/// Calls `IFileOperation::DeleteItems` with `FOFX_RECYCLEONDELETE | FOF_ALLOWUNDO |
/// FOF_NOCONFIRMATION | FOF_NOERRORUI` on the calling STA thread (§3.2). Nothing is lost to a
/// permanent delete by the shell: files carry a keep link through the call and folders' delete
/// walks are refused (`refused_not_recyclable`).
///
/// Each item's handle (read + delete sharing, no write sharing) stays open through PIDL parsing,
/// `PreDeleteItem` verification and the shell's delete; `PostDeleteItem` then confirms through it
/// that the object recycled or deleted was the verified one (see `replaced_after_check`).
///
/// Files individually larger than their volume's Recycle Bin capacity are sent in separate
/// `IFileOperation::DeleteItems` calls after normal items so Windows Shell does not convert
/// smaller sibling items in the same selection into permanent deletes.
///
/// Caller MUST hold a live `ComInit::sta()` on the current thread. Every COM object and PIDL is
/// dropped before `CoFreeUnusedLibrariesEx` runs.
pub fn recycle_bin_delete_items(
    owner_hwnd_raw: usize,
    items: Vec<PinnedRecycleItem>,
    cancel: Arc<AtomicBool>,
    on_progress: Option<RecycleProgressFn>,
) -> ShellRecycleResult {
    recycle_items(
        owner_hwnd_raw,
        items,
        cancel,
        on_progress,
        #[cfg(test)]
        SinkTestHooks::default(),
    )
}

fn recycle_items(
    owner_hwnd_raw: usize,
    items: Vec<PinnedRecycleItem>,
    cancel: Arc<AtomicBool>,
    on_progress: Option<RecycleProgressFn>,
    #[cfg(test)] hooks: SinkTestHooks,
) -> ShellRecycleResult {
    let owner_hwnd = (owner_hwnd_raw != 0).then_some(HWND(owner_hwnd_raw as *mut c_void));
    let mut normal: Vec<PinnedRecycleItem> = Vec::with_capacity(items.len());
    let mut oversized: Vec<PinnedRecycleItem> = Vec::new();
    for item in items {
        if item_exceeds_recycle_capacity(&item) {
            oversized.push(item);
        } else {
            normal.push(item);
        }
    }

    let state = Arc::new(OwnedSinkState::new(
        Arc::clone(&cancel),
        on_progress,
        #[cfg(test)]
        hooks,
    ));
    let mut parse_failures = Vec::new();
    let mut setup_error = None;
    let mut aborted = false;
    let mut overall_hr = 0i32;

    // A batch stopped only because `PreDeleteItem` refused a non-recyclable item is not a user
    // abort: its other items count as not reached and later batches still run.
    let refused = || {
        state
            .refused_not_recyclable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    };
    let mut batches: Vec<Vec<PinnedRecycleItem>> = Vec::with_capacity(1 + oversized.len());
    if !normal.is_empty() {
        batches.push(normal);
    }
    batches.extend(oversized.into_iter().map(|big| vec![big]));
    for batch in batches {
        if aborted || cancel.load(Ordering::Acquire) {
            aborted = true;
            break;
        }
        let refused_before = refused();
        let (a, hr) = match run_single_delete_batch(owner_hwnd, batch, &state, &mut parse_failures)
        {
            Ok(r) => r,
            Err(e) => {
                setup_error = Some(e);
                break;
            }
        };
        let refusal_only = refused() > refused_before && !cancel.load(Ordering::Acquire);
        aborted |= a && !refusal_only;
        if hr != 0 && overall_hr == 0 && !refusal_only {
            overall_hr = hr;
        }
    }

    // Unload shell extension DLLs no longer referenced (§3).
    // SAFETY: Caller holds `ComInit::sta()` on this thread.
    unsafe { CoFreeUnusedLibrariesEx(0, None) };

    // A refused item (and anything inside a refused folder) was left as it was: drop the shell's
    // interim callbacks for it so it is reported once, as refused.
    {
        let refused = state
            .refused_not_recyclable
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let is_refused = |p: &[u16]| {
            let p = strip_extended_prefix(p);
            refused.iter().any(|r| {
                equals_ignore_case(p, r)
                    || (p.len() > r.len()
                        && equals_ignore_case(&p[..r.len()], r)
                        && p[r.len()] == b'\\' as u16)
            })
        };
        state
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|e| !e.item_path.as_deref().is_some_and(is_refused));
        state
            .replaced_after_check
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|r| !is_refused(&r.path));
    }
    let events = std::mem::take(&mut *state.events.lock().unwrap_or_else(|e| e.into_inner()));
    let identity_mismatches = std::mem::take(
        &mut *state
            .identity_mismatches
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    );
    let replaced_after_check = std::mem::take(
        &mut *state
            .replaced_after_check
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    );
    let refused_not_recyclable = std::mem::take(
        &mut *state
            .refused_not_recyclable
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    );
    let uncertain = std::mem::take(&mut *state.uncertain.lock().unwrap_or_else(|e| e.into_inner()));
    let take = |m: &Mutex<Vec<Vec<u16>>>| {
        std::mem::take(&mut *m.lock().unwrap_or_else(|e| e.into_inner()))
    };
    ShellRecycleResult {
        events,
        parse_failures,
        identity_mismatches,
        replaced_after_check,
        refused_not_recyclable,
        uncertain,
        guards_left: take(&state.guards_left),
        guards_only_copy: take(&state.guards_only_copy),
        unverified_names: take(&state.unverified_names),
        aborted,
        overall_hr,
        setup_error,
    }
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

/// Non-interactive Windows context menu exercise for soak testing (`--windows-menu`, §3.3 & §4.6):
/// runs `SHParseDisplayName -> SHBindToParent -> GetUIObjectOf(IContextMenu) -> QueryContextMenu`,
/// drops all COM objects and the `Menu`, and calls `CoFreeUnusedLibrariesEx`, without blocking in
/// `TrackPopupMenuEx`.
pub fn exercise_windows_context_menu(plain_paths: &[WideCString]) -> Result<(), WinError> {
    if plain_paths.is_empty() {
        return Ok(());
    }
    {
        let mut pidls: Vec<Pidl> = Vec::with_capacity(plain_paths.len());
        for p in plain_paths {
            let mut raw_pidl: *mut ITEMIDLIST = std::ptr::null_mut();
            // SAFETY: `p` is validated NUL-terminated UTF-16; returned PIDL is wrapped in `Pidl`.
            unsafe { SHParseDisplayName(p.as_pcwstr(), None, &mut raw_pidl, 0, None) }
                .map_err(|e| WinError::from_windows(&e))?;
            // SAFETY: `SHParseDisplayName` allocated `raw_pidl` with `CoTaskMemAlloc`.
            let Some(pidl) = (unsafe { Pidl::from_raw(raw_pidl.cast::<c_void>()) }) else {
                return Ok(());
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

        // SAFETY: `parent_folder` and `child_ptrs` are valid on this STA thread.
        let cm: IContextMenu =
            unsafe { parent_folder.GetUIObjectOf(HWND::default(), &child_ptrs, None) }
                .map_err(|e| WinError::from_windows(&e))?;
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
    }
    free_unused_com_libraries();
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ComInit;
    use crate::file_ops::{
        OpenAccess, ShareMode, create_relative_file_exclusive, open_existing_dir_follow,
        open_relative_existing, query_attribute_tag, query_file_identity, set_sparse_file_size,
    };
    use std::path::PathBuf;

    fn make_pinned(parent_path: &std::path::Path, name: &str) -> PinnedRecycleItem {
        let ext_parent = WideCString::new(&format!("\\\\?\\{}", parent_path.display())).unwrap();
        let parent_h =
            open_existing_dir_follow(&ext_parent, OpenAccess::DirHold, ShareMode::ReadWrite)
                .unwrap();
        let name_u16: Vec<u16> = name.encode_utf16().collect();
        let item_h = open_relative_existing(
            &parent_h,
            &name_u16,
            OpenAccess::FileRead,
            ShareMode::ReadDelete,
            false,
        )
        .unwrap();
        let id = query_file_identity(&item_h).unwrap();
        let tag = query_attribute_tag(&item_h).unwrap();
        let final_p = final_path_of(&item_h).unwrap();
        let plain = WideCString::from_utf16(strip_extended_prefix(&final_p)).unwrap();
        PinnedRecycleItem {
            plain_path: plain,
            item_handle: item_h,
            parent_handle: parent_h,
            expected_item_id: (id.volume_serial, id.file_id),
            expected_is_dir: tag.is_dir(),
            expected_is_surrogate: tag.reparse_kind().is_name_surrogate(),
        }
    }

    fn cleanup_recycled(events: &[ShellDeleteEvent]) {
        for ev in events {
            if let Some(ref p) = ev.newly_created_path {
                let s = String::from_utf16_lossy(p);
                let pb = PathBuf::from(&s);
                if pb.is_dir() {
                    let _ = std::fs::remove_dir_all(&pb);
                } else {
                    let _ = std::fs::remove_file(&pb);
                }
                // Also remove the companion `$I...` metadata file in `$Recycle.Bin`.
                if let (Some(parent), Some(fname)) = (pb.parent(), pb.file_name()) {
                    let fname_s = fname.to_string_lossy();
                    if let Some(rest) = fname_s.strip_prefix("$R") {
                        let _ = std::fs::remove_file(parent.join(format!("$I{rest}")));
                    }
                }
            }
        }
    }

    #[test]
    fn pinned_recycle_bin_handoff_recycles_file_and_dir_and_rejects_mismatch() {
        // Holds handles and a COM init, so it must not overlap the baseline-counter tests.
        let _guard = crate::tests::COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = std::env::temp_dir().join(format!(
            "qx_win_pinned_recycle_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("folder")).unwrap();
        std::fs::write(root.join("file.txt"), b"hello pinned recycle").unwrap();
        std::fs::write(root.join("folder").join("nested.txt"), b"nested").unwrap();
        std::fs::write(root.join("mismatch.txt"), b"must survive").unwrap();

        let pinned_file = make_pinned(&root, "file.txt");
        let pinned_dir = make_pinned(&root, "folder");
        let mut bad = make_pinned(&root, "mismatch.txt");
        bad.expected_item_id.1[0] ^= 0xFF;

        // The pin denies write sharing: the verified object cannot be rewritten in place.
        assert!(
            std::fs::OpenOptions::new()
                .write(true)
                .open(root.join("file.txt"))
                .is_err(),
            "pinned item handle must block writes"
        );

        let res = recycle_bin_delete_items(
            0,
            vec![pinned_file, pinned_dir, bad],
            Arc::new(AtomicBool::new(false)),
            None,
        );
        cleanup_recycled(&res.events);

        assert_eq!(
            res.identity_mismatches.len(),
            1,
            "mismatched item must be rejected before shell delete: {res:?}"
        );
        assert!(
            root.join("mismatch.txt").exists(),
            "mismatched item must survive untouched"
        );
        assert!(
            !root.join("file.txt").exists(),
            "pinned file must be recycled cleanly: {res:?}"
        );
        assert!(
            !root.join("folder").exists(),
            "pinned directory must be recycled cleanly: {res:?}"
        );
        let recycled_count = res
            .events
            .iter()
            .filter(|e| e.hr >= 0 && e.newly_created_present)
            .count();
        assert_eq!(
            recycled_count, 2,
            "both verified items must be restorable in Recycle Bin: {res:?}"
        );
        assert!(res.replaced_after_check.is_empty(), "{res:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An item swapped for another object after `PreDeleteItem` approved it is caught through the
    /// pinned handle: the shell recycled the replacement (restorable), the original is untouched
    /// at its new name, and the item is reported.
    #[test]
    fn item_replaced_after_pre_delete_is_reported_and_original_survives() {
        let _guard = crate::tests::COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = std::env::temp_dir().join(format!(
            "qx_win_replaced_recycle_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("victim.txt"), b"ORIGINAL").unwrap();
        let pinned = make_pinned(&root, "victim.txt");

        let root_c = root.clone();
        let swapped = Arc::new(AtomicBool::new(false));
        let swapped_c = Arc::clone(&swapped);
        let res = recycle_items(
            0,
            vec![pinned],
            Arc::new(AtomicBool::new(false)),
            None,
            SinkTestHooks {
                after_pre_delete: Some(Box::new(move |_| {
                    let ok = std::fs::rename(root_c.join("victim.txt"), root_c.join("aside.txt"))
                        .is_ok()
                        && std::fs::write(root_c.join("victim.txt"), b"REPLACEMENT").is_ok();
                    swapped_c.store(ok, Ordering::Release);
                })),
                ..Default::default()
            },
        );
        let recycled: Vec<Vec<u8>> = res
            .events
            .iter()
            .filter_map(|e| e.newly_created_path.as_ref())
            .filter_map(|p| std::fs::read(PathBuf::from(String::from_utf16_lossy(p))).ok())
            .collect();
        cleanup_recycled(&res.events);

        assert!(swapped.load(Ordering::Acquire), "test must swap the item");
        assert_eq!(
            std::fs::read(root.join("aside.txt")).unwrap(),
            b"ORIGINAL",
            "the verified original must survive"
        );
        assert_eq!(res.replaced_after_check.len(), 1, "{res:?}");
        // Exactly one restorable item, and it is the replacement.
        assert_eq!(recycled, vec![b"REPLACEMENT".to_vec()], "{res:?}");
        let replaced = &res.replaced_after_check[0];
        let bin_path = res
            .events
            .iter()
            .find_map(|e| e.newly_created_path.clone())
            .expect("the shell reported where it recycled the item");
        assert_eq!(replaced.recycled_as.as_ref(), Some(&bin_path), "{res:?}");
        let original = String::from_utf16_lossy(replaced.original_now_at.as_ref().unwrap());
        assert!(original.ends_with("aside.txt"), "{original}");
        assert!(
            !std::fs::read_dir(&root).unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("~qx-keep-")),
            "keep link must be removed"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "qx_win_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// A 2 TiB sparse file: larger than any Recycle Bin, so the shell deletes it permanently.
    fn make_oversized(root: &std::path::Path, name: &str) -> bool {
        let dir = WideCString::new(&format!("\\\\?\\{}", root.display())).unwrap();
        let Ok(dir_h) =
            open_existing_dir_follow(&dir, OpenAccess::DirCreateWrite, ShareMode::ReadWrite)
        else {
            return false;
        };
        let name_w: Vec<u16> = name.encode_utf16().collect();
        create_relative_file_exclusive(
            &dir_h,
            &name_w,
            OpenAccess::FileReadWriteDelete,
            ShareMode::All,
            false,
        )
        .is_ok_and(|fh| set_sparse_file_size(&fh, 2 * 1024 * 1024 * 1024 * 1024).is_ok())
    }

    fn keep_links_in(root: &std::path::Path) -> Vec<PathBuf> {
        std::fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("~qx-keep-"))
            })
            .collect()
    }

    fn recyclable_temp_volume() -> bool {
        let root = WideCString::new(&std::env::temp_dir().display().to_string()[..3]).unwrap();
        can_volume_recycle(&root)
    }

    /// Round 5, item 2: a keep link that cannot be unlinked (held open without delete sharing)
    /// stays on record and is reported with its path; the recycled item is still counted.
    #[test]
    fn keep_link_unlink_failure_is_reported_with_its_path() {
        let _guard = crate::tests::COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = temp_root("keep_unlink_fail");
        std::fs::write(root.join("file.txt"), b"DATA").unwrap();
        let pinned = make_pinned(&root, "file.txt");
        let held: Arc<Mutex<Option<std::fs::File>>> = Arc::new(Mutex::new(None));
        let (held_c, root_c) = (Arc::clone(&held), root.clone());
        let res = recycle_items(
            0,
            vec![pinned],
            Arc::new(AtomicBool::new(false)),
            None,
            SinkTestHooks {
                before_settle: Some(Box::new(move |_| {
                    use std::os::windows::fs::OpenOptionsExt;
                    let keep = keep_links_in(&root_c).pop().expect("keep link exists");
                    // FILE_SHARE_READ only: our delete-access open of the keep link must fail.
                    let f = std::fs::OpenOptions::new()
                        .read(true)
                        .share_mode(1)
                        .open(keep)
                        .unwrap();
                    *held_c.lock().unwrap() = Some(f);
                })),
                ..Default::default()
            },
        );
        drop(held.lock().unwrap().take());
        cleanup_recycled(&res.events);

        let keeps = keep_links_in(&root);
        assert_eq!(keeps.len(), 1, "the keep link must not be dropped silently");
        assert_eq!(res.guards_left.len(), 1, "{res:?}");
        assert!(
            String::from_utf16_lossy(&res.guards_left[0])
                .ends_with(&*keeps[0].file_name().unwrap().to_string_lossy()),
            "{res:?}"
        );
        assert_eq!(std::fs::read(&keeps[0]).unwrap(), b"DATA");
        assert_eq!(
            res.events
                .iter()
                .filter(|e| e.hr >= 0 && e.newly_created_present)
                .count(),
            1,
            "{res:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Round 5, item 2: the shell deletes the selected name and something else takes it before
    /// the restore. The data stays under the keep link, which is reported with its path, and the
    /// item's outcome is uncertain (never "deleted").
    #[test]
    fn occupied_restore_name_keeps_the_guard_and_reports_it() {
        let _guard = crate::tests::COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = temp_root("keep_restore_taken");
        if !recyclable_temp_volume() || !make_oversized(&root, "big.bin") {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let pinned = make_pinned(&root, "big.bin");
        let root_c = root.clone();
        let res = recycle_items(
            0,
            vec![pinned],
            Arc::new(AtomicBool::new(false)),
            None,
            SinkTestHooks {
                before_settle: Some(Box::new(move |_| {
                    std::fs::write(root_c.join("big.bin"), b"NEWCOMER").unwrap();
                })),
                ..Default::default()
            },
        );
        cleanup_recycled(&res.events);

        let keeps = keep_links_in(&root);
        assert_eq!(keeps.len(), 1, "{res:?}");
        assert_eq!(
            std::fs::metadata(&keeps[0]).unwrap().len(),
            2 * 1024 * 1024 * 1024 * 1024,
            "the data must be kept under the keep link"
        );
        assert_eq!(std::fs::read(root.join("big.bin")).unwrap(), b"NEWCOMER");
        assert_eq!(res.guards_only_copy.len(), 1, "{res:?}");
        assert!(res.guards_left.is_empty(), "{res:?}");
        assert_eq!(res.uncertain.len(), 1, "{res:?}");
        assert!(
            !res.events
                .iter()
                .any(|e| e.hr >= 0 && !e.newly_created_present),
            "must not be reported as deleted: {res:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Round 5, item 3: a file that already has a second hard link. The shell deletes the
    /// selected name (too large to recycle); the link count would still be 2, but the decision
    /// is made from the selected name's identity, so the name is restored and both names survive.
    #[test]
    fn existing_hard_link_does_not_hide_a_deleted_selected_name() {
        let _guard = crate::tests::COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = temp_root("keep_existing_link");
        if !recyclable_temp_volume() || !make_oversized(&root, "big.bin") {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        std::fs::hard_link(root.join("big.bin"), root.join("other.bin")).unwrap();
        let pinned = make_pinned(&root, "big.bin");
        let res = recycle_items(
            0,
            vec![pinned],
            Arc::new(AtomicBool::new(false)),
            None,
            SinkTestHooks::default(),
        );
        cleanup_recycled(&res.events);

        assert!(
            root.join("big.bin").exists(),
            "selected name must survive: {res:?}"
        );
        assert!(
            root.join("other.bin").exists(),
            "existing link must survive"
        );
        assert_eq!(res.refused_not_recyclable.len(), 1, "{res:?}");
        assert!(
            res.guards_left.is_empty() && res.uncertain.is_empty(),
            "{res:?}"
        );
        assert!(keep_links_in(&root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A sink with `items` pinned as approved by `PreDeleteItem`, for driving callbacks directly.
    fn approved_sink(
        items: Vec<(PinnedRecycleItem, Option<Vec<u16>>)>,
    ) -> (Arc<OwnedSinkState>, IFileOperationProgressSink) {
        let state = Arc::new(OwnedSinkState::new(
            Arc::new(AtomicBool::new(false)),
            None,
            SinkTestHooks::default(),
        ));
        *state.pinned.lock().unwrap() = items
            .into_iter()
            .map(|(item, keep_link)| {
                let plain = item.plain_path.as_slice_without_nul().to_vec();
                PinnedSlot {
                    leaf: plain
                        .rsplit(|&c| c == b'\\' as u16)
                        .next()
                        .unwrap()
                        .to_vec(),
                    plain_path: plain,
                    item_handle: item.item_handle,
                    parent_handle: item.parent_handle,
                    keep_link,
                    expected_item_id: item.expected_item_id,
                    expected_is_dir: item.expected_is_dir,
                    expected_is_surrogate: item.expected_is_surrogate,
                    approved: true,
                }
            })
            .collect();
        let sink: IFileOperationProgressSink = RecycleProgressSink {
            state: Arc::clone(&state),
        }
        .into();
        (state, sink)
    }

    fn shell_item(path: &[u16]) -> IShellItem {
        let w = WideCString::from_utf16(path).unwrap();
        // SAFETY: `w` is a NUL-terminated path alive for the call.
        unsafe { windows::Win32::UI::Shell::SHCreateItemFromParsingName(w.as_pcwstr(), None) }
            .unwrap()
    }

    /// Round 6, item 3: a success callback that names no pinned item adds nothing to the
    /// totals, and an approved item left without a confirmed outcome is reported as unknown.
    #[test]
    fn unmatched_success_callback_counts_nothing_and_item_is_unknown() {
        let _guard = crate::tests::COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = temp_root("unmatched_cb");
        std::fs::write(root.join("a.txt"), b"A").unwrap();
        std::fs::write(root.join("other.txt"), b"O").unwrap();
        let pinned = make_pinned(&root, "a.txt");
        let a_path = pinned.plain_path.as_slice_without_nul().to_vec();
        let other = shell_item(
            &[
                &a_path[..a_path.len() - 5],
                &"other.txt".encode_utf16().collect::<Vec<_>>(),
            ]
            .concat(),
        );
        let (state, sink) = approved_sink(vec![(pinned, None)]);
        // SAFETY: Valid sink and item on this STA thread.
        unsafe {
            sink.PostDeleteItem(0, &other, HRESULT(0), &other).unwrap();
            sink.PostDeleteItem(0, &other, HRESULT(0), None).unwrap();
        }
        assert!(state.events.lock().unwrap().is_empty());
        settle_keep_links(&state);
        assert!(state.events.lock().unwrap().is_empty());
        assert_eq!(*state.uncertain.lock().unwrap(), vec![a_path]);
        drop(sink);
        drop(state);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Round 6, item 3 (security check detail) and item 2: the shell deleted the selected name
    /// and the keep link cannot be reopened. The delete is not counted; the item is unknown once,
    /// and the keep name is reported as unverified, not as a removable second name.
    #[test]
    fn deleted_name_with_unopenable_keep_link_is_unknown_once() {
        let _guard = crate::tests::COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = temp_root("keep_unopenable");
        std::fs::write(root.join("b.txt"), b"B").unwrap();
        let pinned = make_pinned(&root, "b.txt");
        let b_path = pinned.plain_path.as_slice_without_nul().to_vec();
        let keep = keep_link_name();
        create_hard_link_by_handle(&pinned.item_handle, &pinned.parent_handle, &keep).unwrap();
        let item = shell_item(&b_path);
        let (state, sink) = approved_sink(vec![(pinned, Some(keep.clone()))]);
        std::fs::remove_file(root.join("b.txt")).unwrap();
        // SAFETY: Valid sink and item on this STA thread.
        unsafe { sink.PostDeleteItem(0, &item, HRESULT(0), None) }.unwrap();
        assert_eq!(state.events.lock().unwrap().len(), 1);
        std::fs::rename(
            root.join(String::from_utf16_lossy(&keep)),
            root.join("moved.tmp"),
        )
        .unwrap();
        settle_keep_links(&state);
        assert!(state.events.lock().unwrap().is_empty());
        assert_eq!(*state.uncertain.lock().unwrap(), vec![b_path]);
        assert_eq!(state.unverified_names.lock().unwrap().len(), 1);
        assert!(state.guards_left.lock().unwrap().is_empty());
        assert!(state.guards_only_copy.lock().unwrap().is_empty());
        assert_eq!(std::fs::read(root.join("moved.tmp")).unwrap(), b"B");
        drop(sink);
        drop(state);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Round 6, item 4: a later batch whose shell setup fails does not drop the earlier batch's
    /// results; the error comes back with them.
    #[test]
    fn setup_error_keeps_earlier_batch_results() {
        let _guard = crate::tests::COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = temp_root("setup_error");
        if !recyclable_temp_volume() || !make_oversized(&root, "big.bin") {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        std::fs::write(root.join("small.txt"), b"S").unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let calls_c = Arc::clone(&calls);
        let res = recycle_items(
            0,
            vec![
                make_pinned(&root, "small.txt"),
                make_pinned(&root, "big.bin"),
            ],
            Arc::new(AtomicBool::new(false)),
            None,
            SinkTestHooks {
                fail_setup: Some(Box::new(move || {
                    calls_c.fetch_add(1, Ordering::SeqCst) == 1
                })),
                ..Default::default()
            },
        );
        cleanup_recycled(&res.events);

        assert!(res.setup_error.is_some(), "{res:?}");
        assert_eq!(
            res.events
                .iter()
                .filter(|e| e.hr >= 0 && e.newly_created_present)
                .count(),
            1,
            "the first batch's recycle must be kept: {res:?}"
        );
        assert!(!root.join("small.txt").exists());
        assert!(root.join("big.bin").exists());
        assert!(keep_links_in(&root).is_empty(), "{res:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Round 7, item 2: after the shell call the keep name holds another file. The handle that
    /// would remove it reads a different ID, so the name is reported as unverified (no delete
    /// advice) and the other file is left alone.
    #[test]
    fn keep_name_holding_another_file_is_unverified_not_a_guard() {
        let _guard = crate::tests::COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = temp_root("keep_swapped");
        std::fs::write(root.join("file.txt"), b"DATA").unwrap();
        let pinned = make_pinned(&root, "file.txt");
        let root_c = root.clone();
        let res = recycle_items(
            0,
            vec![pinned],
            Arc::new(AtomicBool::new(false)),
            None,
            SinkTestHooks {
                before_settle: Some(Box::new(move |_| {
                    let keep = keep_links_in(&root_c).pop().expect("keep link exists");
                    std::fs::remove_file(&keep).unwrap();
                    std::fs::write(&keep, b"SOMEONE_ELSE").unwrap();
                })),
                ..Default::default()
            },
        );
        cleanup_recycled(&res.events);

        assert!(res.guards_left.is_empty(), "{res:?}");
        assert!(res.guards_only_copy.is_empty(), "{res:?}");
        assert_eq!(res.unverified_names.len(), 1, "{res:?}");
        let keeps = keep_links_in(&root);
        assert_eq!(keeps.len(), 1);
        assert_eq!(std::fs::read(&keeps[0]).unwrap(), b"SOMEONE_ELSE");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Round 7, item 3: the shell reports a recycle whose bin path cannot be read (unknown), and
    /// the selected name is then restored from the keep link. The item ends in exactly one
    /// state: skipped (left as it was), no longer unknown.
    #[test]
    fn restored_item_after_unreadable_bin_path_is_counted_once() {
        let _guard = crate::tests::COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = temp_root("restore_once");
        std::fs::write(root.join("c.txt"), b"C").unwrap();
        let pinned = make_pinned(&root, "c.txt");
        let c_path = pinned.plain_path.as_slice_without_nul().to_vec();
        let keep = keep_link_name();
        create_hard_link_by_handle(&pinned.item_handle, &pinned.parent_handle, &keep).unwrap();
        let item = shell_item(&c_path);
        // The Recycle Bin folder itself: a shell item with no file-system path.
        let no_path: Vec<u16> = "::{645FF040-5081-101B-9F08-00AA002F954E}"
            .encode_utf16()
            .collect();
        let bin_item = shell_item(&no_path);
        let (state, sink) = approved_sink(vec![(pinned, Some(keep.clone()))]);
        std::fs::remove_file(root.join("c.txt")).unwrap();
        // SAFETY: Valid sink and items on this STA thread.
        unsafe { sink.PostDeleteItem(0, &item, HRESULT(0), &bin_item) }.unwrap();
        assert_eq!(*state.uncertain.lock().unwrap(), vec![c_path.clone()]);
        settle_keep_links(&state);
        assert!(state.uncertain.lock().unwrap().is_empty());
        assert_eq!(*state.refused_not_recyclable.lock().unwrap(), vec![c_path]);
        assert!(state.events.lock().unwrap().is_empty());
        assert_eq!(std::fs::read(root.join("c.txt")).unwrap(), b"C");
        assert!(keep_links_in(&root).is_empty());
        drop(sink);
        drop(state);
        let _ = std::fs::remove_dir_all(&root);
    }
}

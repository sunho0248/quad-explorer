//! Shell icon and type-name lookups (docs/architecture.md §3.1). Call these only on the shell
//! thread: `SHGetFileInfoW` can load shell extensions and, for per-file icons, touch the file.

use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::UI::Controls::{HIMAGELIST, ILD_TRANSPARENT, ImageList_Draw};
use windows::Win32::UI::Shell::{
    SHFILEINFOW, SHGFI_ICON, SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGFI_TYPENAME,
    SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW,
};
use windows::Win32::UI::WindowsAndMessaging::{DI_NORMAL, DrawIconEx};
use windows::core::PCWSTR;

use crate::{Icon, MemDc, WideCStr};

/// The shell's process-wide small system image list. Owned by the shell and never destroyed by
/// us, so this is a plain copyable value (no leak is possible: we never create an image list).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SysImageList(usize);

impl SysImageList {
    /// Draws image `index` at `(x, y)`; an out-of-range index draws nothing.
    pub fn draw(self, dc: &MemDc, index: i32, x: i32, y: i32) {
        // SAFETY: `self.0` came from `SHGetFileInfoW(SHGFI_SYSICONINDEX)` and stays valid for
        // the process lifetime; `dc` is a valid memory DC.
        let _ = unsafe {
            ImageList_Draw(
                HIMAGELIST(self.0 as isize),
                index,
                dc.as_raw(),
                x,
                y,
                ILD_TRANSPARENT,
            )
        };
    }
}

/// Icon index and display type name for a file type, looked up from `name` + `attrs` only
/// (`SHGFI_USEFILEATTRIBUTES`: the file is never opened).
pub struct TypeInfo {
    pub image_list: SysImageList,
    pub icon_index: i32,
    pub type_name: Vec<u16>,
}

pub fn type_info(name: &WideCStr, attrs: u32) -> Option<TypeInfo> {
    let mut info = SHFILEINFOW::default();
    // SAFETY: `name` is NUL-terminated; `info` is a valid out struct of the given size.
    let himl = unsafe {
        SHGetFileInfoW(
            PCWSTR(name.as_slice_with_nul().as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(attrs),
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_TYPENAME | SHGFI_USEFILEATTRIBUTES,
        )
    };
    if himl == 0 {
        return None;
    }
    let len = info
        .szTypeName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szTypeName.len());
    Some(TypeInfo {
        image_list: SysImageList(himl),
        icon_index: info.iIcon,
        type_name: info.szTypeName[..len].to_vec(),
    })
}

/// Loads the file's own small icon (for `.exe`, `.lnk`, `.ico`, ...). Reads the file.
pub fn file_small_icon(path: &WideCStr) -> Option<Icon> {
    let mut info = SHFILEINFOW::default();
    // SAFETY: `path` is NUL-terminated; `info` is a valid out struct of the given size.
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(path.as_slice_with_nul().as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_SMALLICON,
        )
    };
    if ok == 0 || info.hIcon.is_invalid() {
        return None;
    }
    // SAFETY: `SHGFI_ICON` hands the caller a new icon it must destroy; `Icon` owns it now.
    unsafe { Icon::from_raw(info.hIcon).ok() }
}

impl Icon {
    /// Draws this icon at `(x, y)` scaled to `size` x `size` pixels.
    pub fn draw(&self, dc: &MemDc, x: i32, y: i32, size: i32) {
        // SAFETY: `self` owns a valid HICON and `dc` is a valid memory DC.
        let _ = unsafe {
            DrawIconEx(
                dc.as_raw(),
                x,
                y,
                self.as_raw(),
                size,
                size,
                0,
                None,
                DI_NORMAL,
            )
        };
    }
}

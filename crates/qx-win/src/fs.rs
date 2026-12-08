//! Safe Win32 filesystem helpers built on `GetFileInformationByHandleEx` and `WinHandle`.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::{WideCStr, WinError, WinHandle};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, ERROR_OPERATION_ABORTED, ERROR_PATH_NOT_FOUND,
    FILETIME, SYSTEMTIME,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_FULL_DIR_INFO,
    FILE_LIST_DIRECTORY, FILE_NAME_NORMALIZED, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileFullDirectoryInfo, FileFullDirectoryRestartInfo, FileTimeToLocalFileTime,
    FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, GETFINALPATHNAMEBYHANDLE_FLAGS,
    GetDriveTypeW, GetFileAttributesExW, GetFileExInfoStandard, GetFileInformationByHandleEx,
    GetFinalPathNameByHandleW, GetFullPathNameW, MOVE_FILE_FLAGS, MoveFileExW, OPEN_EXISTING,
    VOLUME_NAME_DOS, WIN32_FILE_ATTRIBUTE_DATA, WIN32_FIND_DATAW,
};
use windows::Win32::System::Time::FileTimeToSystemTime;

/// 64 KiB batch buffer length in `u64` units (guarantees 8-byte alignment for `FILE_FULL_DIR_INFO`).
pub const DIR_BUFFER_U64_LEN: usize = (64 * 1024) / size_of::<u64>();

/// Result of a directory enumeration pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnumStatus {
    Completed,
    Cancelled,
}

/// Local calendar date/time components for display formatting without heap allocations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDateTime {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
}

/// Win32 `DRIVE_REMOTE` constant from `winbase.h`.
const DRIVE_REMOTE: u32 = 4;

/// Returns `true` if `root` (e.g. `Z:\`) is a mapped network/remote drive (`DRIVE_REMOTE`).
///
/// Queries the local kernel mount table via `GetDriveTypeW` without sending network I/O.
pub fn is_remote_drive_root(root: &WideCStr) -> bool {
    // SAFETY: `root` is validated NUL-terminated UTF-16.
    unsafe { GetDriveTypeW(root.as_pcwstr()) == DRIVE_REMOTE }
}

/// Whether the drive at `root` (e.g. `C:\`) is local: `DRIVE_REMOTE` is not, while
/// `DRIVE_UNKNOWN` and `DRIVE_NO_ROOT_DIR` are unknown (`None`). Uses `GetDriveTypeW`.
pub fn drive_root_is_local(root: &WideCStr) -> Option<bool> {
    // SAFETY: `root` is validated NUL-terminated UTF-16.
    drive_type_is_local(unsafe { GetDriveTypeW(root.as_pcwstr()) })
}

/// `GetDriveTypeW` result → local? (`0` unknown, `1` no root dir, `4` remote).
fn drive_type_is_local(drive_type: u32) -> Option<bool> {
    match drive_type {
        0 | 1 => None,
        DRIVE_REMOTE => Some(false),
        _ => Some(true),
    }
}

/// Renames `from` to `to` and fails if `to` already exists (`MoveFileExW` without
/// `MOVEFILE_REPLACE_EXISTING`): never replaces anything.
pub fn rename_no_replace(from: &WideCStr, to: &WideCStr) -> Result<(), WinError> {
    // SAFETY: both paths are validated NUL-terminated UTF-16.
    unsafe { MoveFileExW(from.as_pcwstr(), to.as_pcwstr(), MOVE_FILE_FLAGS(0)) }
        .map_err(|e| WinError::from_windows(&e))
}

/// Atomically replaces `to` with `from` on the same volume (`MoveFileExW` with
/// `MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`), per docs/architecture.md §7.
pub fn rename_replace_existing(from: &WideCStr, to: &WideCStr) -> Result<(), WinError> {
    use windows::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};
    // SAFETY: both paths are validated NUL-terminated UTF-16.
    unsafe {
        MoveFileExW(
            from.as_pcwstr(),
            to.as_pcwstr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| WinError::from_windows(&e))
}

/// The path an open `handle` really refers to, links and junctions resolved (`GetFinalPathNameByHandleW`),
/// e.g. `\\?\C:\dir` or `\\?\UNC\server\share\dir`.
pub fn final_path_of(handle: &WinHandle) -> Result<Vec<u16>, WinError> {
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: `handle` is a valid open handle; `buf` is a writable UTF-16 buffer.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                handle.as_raw(),
                &mut buf,
                GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_DOS.0),
            )
        } as usize;
        if n == 0 {
            return Err(WinError::last());
        }
        if n < buf.len() {
            buf.truncate(n);
            return Ok(buf);
        }
        buf.resize(n + 1, 0);
    }
}

/// Normalizes a Win32 path via `GetFullPathNameW` (returns UTF-16 without trailing NUL).
pub fn get_full_path_name(input: &WideCStr) -> Result<Vec<u16>, WinError> {
    // First pass: query required length (in UTF-16 code units, including NUL).
    // SAFETY: `input` is validated NUL-terminated UTF-16.
    let needed = unsafe { GetFullPathNameW(input.as_pcwstr(), None, None) };
    if needed == 0 {
        return Err(WinError::last());
    }
    let mut buf = vec![0u16; needed as usize + 1];
    // SAFETY: `buf` has space for `needed` code units including NUL.
    let written = unsafe { GetFullPathNameW(input.as_pcwstr(), Some(&mut buf), None) };
    if written == 0 {
        return Err(WinError::last());
    }
    let len = (written as usize).min(buf.len());
    buf.truncate(len);
    Ok(buf)
}

/// Metadata returned by `stat_entry` for a single file or directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryStat {
    pub size: u64,
    pub mtime: i64,
    pub attrs: u32,
}

/// On-disk metadata plus exact on-disk UTF-16 filename returned by `stat_entry_with_name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryStatWithName {
    pub exact_name: Option<Vec<u16>>,
    pub stat: EntryStat,
}

/// Opens a directory handle with `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED` for
/// overlapped `ReadDirectoryChangesW` change watching (docs/architecture.md §2.4).
pub fn open_directory_for_watch(extended_path: &WideCStr) -> Result<WinHandle, WinError> {
    // SAFETY: `extended_path` is validated NUL-terminated UTF-16; handle is wrapped in `WinHandle`.
    let raw = unsafe {
        CreateFileW(
            extended_path.as_pcwstr(),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            None,
        )
    }
    .map_err(|e| WinError::from_windows(&e))?;
    // SAFETY: `CreateFileW` succeeded and returned a freshly owned directory handle.
    unsafe { WinHandle::from_raw(raw) }
}

/// Queries basic metadata for a single entry via `GetFileAttributesExW`.
///
/// Returns `Ok(None)` when the path no longer exists (`ERROR_FILE_NOT_FOUND` / `ERROR_PATH_NOT_FOUND`).
pub fn stat_entry(extended_path: &WideCStr) -> Result<Option<EntryStat>, WinError> {
    let mut data = WIN32_FILE_ATTRIBUTE_DATA::default();
    // SAFETY: `extended_path` is validated NUL-terminated UTF-16; `data` matches `GetFileExInfoStandard`.
    let res = unsafe {
        GetFileAttributesExW(
            extended_path.as_pcwstr(),
            GetFileExInfoStandard,
            (&mut data as *mut WIN32_FILE_ATTRIBUTE_DATA).cast(),
        )
    };
    if let Err(err) = res {
        let code = WinError::from_windows(&err);
        if code.code() == ERROR_FILE_NOT_FOUND.0 || code.code() == ERROR_PATH_NOT_FOUND.0 {
            return Ok(None);
        }
        return Err(code);
    }
    let size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
    let mtime = (((data.ftLastWriteTime.dwHighDateTime as u64) << 32)
        | (data.ftLastWriteTime.dwLowDateTime as u64)) as i64;
    Ok(Some(EntryStat {
        size,
        mtime,
        attrs: data.dwFileAttributes,
    }))
}

/// Queries metadata AND the exact on-disk UTF-16 filename spelling via `FindFirstFileExW`
/// (resolving case-only renames such as `Report.txt` -> `REPORT.txt` in a single kernel call).
///
/// Falls back to `stat_entry` if the leaf component contains wildcard characters (`*` or `?`).
pub fn stat_entry_with_name(
    extended_path: &WideCStr,
) -> Result<Option<EntryStatWithName>, WinError> {
    let slice = extended_path.as_slice_without_nul();
    let leaf = slice.rsplit(|&c| c == b'\\' as u16).next().unwrap_or(slice);
    if leaf.is_empty() || leaf.contains(&(b'*' as u16)) || leaf.contains(&(b'?' as u16)) {
        return Ok(stat_entry(extended_path)?.map(|stat| EntryStatWithName {
            exact_name: None,
            stat,
        }));
    }

    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `extended_path` is validated NUL-terminated UTF-16; returned handle is immediately
    // wrapped in `FindHandle` so `FindClose` always runs on drop.
    let res = unsafe {
        FindFirstFileExW(
            extended_path.as_pcwstr(),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast(),
            FindExSearchNameMatch,
            None,
            windows::Win32::Storage::FileSystem::FIND_FIRST_EX_FLAGS(0),
        )
    };
    let raw = match res {
        Ok(h) => h,
        Err(err) => {
            let code = WinError::from_windows(&err);
            if code.code() == ERROR_FILE_NOT_FOUND.0 || code.code() == ERROR_PATH_NOT_FOUND.0 {
                return Ok(None);
            }
            return Err(code);
        }
    };
    // SAFETY: `FindFirstFileExW` succeeded and returned a freshly owned search handle.
    let _find_guard = unsafe { crate::FindHandle::from_raw(raw)? };

    let name_len = data
        .cFileName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(data.cFileName.len());
    let exact_name = if name_len > 0 {
        Some(data.cFileName[..name_len].to_vec())
    } else {
        None
    };
    let size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
    let mtime = (((data.ftLastWriteTime.dwHighDateTime as u64) << 32)
        | (data.ftLastWriteTime.dwLowDateTime as u64)) as i64;
    Ok(Some(EntryStatWithName {
        exact_name,
        stat: EntryStat {
            size,
            mtime,
            attrs: data.dwFileAttributes,
        },
    }))
}

/// Opens a directory handle for enumeration with `GetFileInformationByHandleEx`.
pub fn open_directory_for_listing(extended_path: &WideCStr) -> Result<WinHandle, WinError> {
    // SAFETY: `extended_path` is validated NUL-terminated UTF-16; handle is wrapped in `WinHandle`.
    let raw = unsafe {
        CreateFileW(
            extended_path.as_pcwstr(),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .map_err(|e| WinError::from_windows(&e))?;
    // SAFETY: `CreateFileW` succeeded and returned a freshly owned directory handle.
    unsafe { WinHandle::from_raw(raw) }
}

/// Event yielded during batched directory enumeration.
pub enum DirBatchEvent<'a> {
    Entry {
        name: &'a [u16],
        size: u64,
        mtime: i64,
        attrs: u32,
    },
    BatchEnd,
}

/// Enumerates a directory in 64 KiB batches using `GetFileInformationByHandleEx(FileFullDirectoryInfo)`.
///
/// Yields `DirBatchEvent::Entry` for each entry other than `.` and `..`, followed by
/// `DirBatchEvent::BatchEnd` after each 64 KiB OS buffer. Checks `cancel` between batches and
/// treats `ERROR_OPERATION_ABORTED` when cancelled as `Ok(EnumStatus::Cancelled)`.
pub fn enumerate_directory_batches(
    dir_handle: &WinHandle,
    buf: &mut [u64],
    cancel: &AtomicBool,
    mut on_event: impl FnMut(DirBatchEvent<'_>),
) -> Result<EnumStatus, WinError> {
    let byte_len = std::mem::size_of_val(buf);
    let byte_len_u32 = u32::try_from(byte_len).unwrap_or(u32::MAX);
    let min_header = size_of::<FILE_FULL_DIR_INFO>();
    if byte_len < min_header {
        return Err(WinError(
            windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER.0,
        ));
    }

    let mut class = FileFullDirectoryRestartInfo;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Ok(EnumStatus::Cancelled);
        }

        // SAFETY: `dir_handle` is a valid directory handle; `buf` is 8-byte aligned with `byte_len_u32` bytes.
        let res = unsafe {
            GetFileInformationByHandleEx(
                dir_handle.as_raw(),
                class,
                buf.as_mut_ptr().cast(),
                byte_len_u32,
            )
        };

        if let Err(err) = res {
            let code = WinError::from_windows(&err);
            if code.code() == ERROR_NO_MORE_FILES.0 {
                return Ok(EnumStatus::Completed);
            }
            if code.code() == ERROR_OPERATION_ABORTED.0 && cancel.load(Ordering::Acquire) {
                return Ok(EnumStatus::Cancelled);
            }
            return Err(code);
        }

        class = FileFullDirectoryInfo;

        let base = buf.as_ptr().cast::<u8>();
        let mut off = 0usize;
        let name_field_off = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);

        loop {
            if off
                .checked_add(name_field_off)
                .is_none_or(|end| end > byte_len)
            {
                break;
            }
            // SAFETY: `off` is within `buf` and 8-byte aligned (Windows aligns `NextEntryOffset` to 8 bytes).
            let info = unsafe { &*(base.add(off).cast::<FILE_FULL_DIR_INFO>()) };
            let name_bytes = info.FileNameLength as usize;
            let name_end = off
                .saturating_add(name_field_off)
                .saturating_add(name_bytes);
            if name_end <= byte_len {
                let name_u16_len = name_bytes / 2;
                // SAFETY: `name_end <= byte_len` guarantees all `name_u16_len` code units lie inside `buf`.
                let name =
                    unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), name_u16_len) };
                // Skip "." ([0x2E]) and ".." ([0x2E, 0x2E]).
                if name != [0x002E] && name != [0x002E, 0x002E] {
                    let size = info.EndOfFile.max(0) as u64;
                    on_event(DirBatchEvent::Entry {
                        name,
                        size,
                        mtime: info.LastWriteTime,
                        attrs: info.FileAttributes,
                    });
                }
            }

            if info.NextEntryOffset == 0 {
                break;
            }
            let step = info.NextEntryOffset as usize;
            if step == 0 || !step.is_multiple_of(align_of::<FILE_FULL_DIR_INFO>()) {
                break;
            }
            match off.checked_add(step) {
                Some(next) if next < byte_len => off = next,
                _ => break,
            }
        }

        on_event(DirBatchEvent::BatchEnd);
    }
}

/// Converts a Windows UTC `FILETIME` (100 ns ticks since 1601-01-01) to local calendar parts.
pub fn filetime_to_local_parts(ft_i64: i64) -> Option<LocalDateTime> {
    if ft_i64 <= 0 {
        return None;
    }
    let raw = ft_i64 as u64;
    let utc = FILETIME {
        dwLowDateTime: raw as u32,
        dwHighDateTime: (raw >> 32) as u32,
    };
    let mut local = FILETIME::default();
    let mut st = SYSTEMTIME::default();
    // SAFETY: Valid stack structs.
    unsafe {
        FileTimeToLocalFileTime(&utc, &mut local).ok()?;
        FileTimeToSystemTime(&local, &mut st).ok()?;
    }
    Some(LocalDateTime {
        year: st.wYear,
        month: st.wMonth,
        day: st.wDay,
        hour: st.wHour,
        minute: st.wMinute,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WideCString;

    #[test]
    fn unknown_and_rootless_drives_are_not_local() {
        assert_eq!(drive_type_is_local(0), None, "DRIVE_UNKNOWN");
        assert_eq!(drive_type_is_local(1), None, "DRIVE_NO_ROOT_DIR");
        assert_eq!(drive_type_is_local(DRIVE_REMOTE), Some(false));
        for local in [2, 3, 5, 6] {
            assert_eq!(drive_type_is_local(local), Some(true), "{local}");
        }
        // A letter with nothing mounted is DRIVE_NO_ROOT_DIR from the real call (skipped when
        // every letter is in use).
        if let Some(free) = (b'A'..=b'Z')
            .rev()
            .map(char::from)
            .find(|d| !std::path::Path::new(&format!("{d}:\\")).exists())
        {
            let root = WideCString::new(&format!("{free}:\\")).unwrap();
            assert_eq!(drive_root_is_local(&root), None, "{free}:");
        }
    }
}

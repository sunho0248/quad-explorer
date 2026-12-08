//! Low-level safe Win32 / NT filesystem primitives for PR 4 file operations (docs/architecture.md §3).
//!
//! Safety guarantees enforced at this layer:
//! - Every child below an operation's root is opened via `NtCreateFile` relative to a verified
//!   parent `WinHandle` with `FILE_OPEN_REPARSE_POINT`, validating single-component names (no `\`,
//!   `/`, NUL, `.`, or `..`).
//! - Reparse classification inspects `FileAttributeTagInfo` on the open handle itself and treats
//!   every tag with bit 29 (`IsReparseTagNameSurrogate`) set as a name surrogate that is never
//!   traversed.
//! - Deletion (`FileDispositionInfoEx` / `FileDispositionInfo`) and atomic destination replacement
//!   (`FileRenameInfoEx` with `RootDirectory`) operate directly on held handles.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NO_INTERMEDIATE_BUFFERING, FILE_NON_DIRECTORY_FILE,
    FILE_OPEN, FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    FileLinkInformation, FileRenameInformation, FileRenameInformationEx,
    NTCREATEFILE_CREATE_DISPOSITION, NTCREATEFILE_CREATE_OPTIONS, NtCreateFile,
    NtSetInformationFile,
};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_HANDLE_EOF, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_FUNCTION,
    ERROR_INVALID_NAME, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, ERROR_MR_MID_NOT_FOUND,
    ERROR_NO_MORE_FILES, ERROR_NOT_SUPPORTED, ERROR_OPERATION_ABORTED, HANDLE, NTSTATUS,
    OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, UNICODE_STRING,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, CreateSymbolicLinkW,
    FILE_ACCESS_RIGHTS, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_TAG_INFO, FILE_BASIC_INFO, FILE_BEGIN, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    FILE_DISPOSITION_INFO_EX_FLAGS, FILE_END_OF_FILE_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_NO_BUFFERING, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_FULL_DIR_INFO, FILE_ID_BOTH_DIR_INFO, FILE_ID_INFO, FILE_LIST_DIRECTORY,
    FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_RENAME_INFO,
    FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STORAGE_INFO,
    FILE_STREAM_INFO, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FileAttributeTagInfo, FileBasicInfo,
    FileDispositionInfo, FileDispositionInfoEx, FileEndOfFileInfo, FileFullDirectoryInfo,
    FileFullDirectoryRestartInfo, FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo,
    FileIdInfo, FileStorageInfo, FileStreamInfo, FlushFileBuffers, GETFINALPATHNAMEBYHANDLE_FLAGS,
    GetFileInformationByHandle, GetFileInformationByHandleEx, GetFileSizeEx,
    GetFinalPathNameByHandleW, GetVolumeInformationByHandleW, OPEN_EXISTING, ReadFile,
    SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE, SYMBOLIC_LINK_FLAG_DIRECTORY, SYNCHRONIZE,
    SetFileInformationByHandle, SetFilePointerEx, VOLUME_NAME_GUID, WriteFile,
};
use windows::Win32::System::IO::{DeviceIoControl, IO_STATUS_BLOCK};
use windows::Win32::System::Ioctl::{FSCTL_GET_REPARSE_POINT, FSCTL_SET_REPARSE_POINT};
use windows::core::PWSTR;

use crate::{WideCStr, WinError, WinHandle};

/// `DELETE` standard access right (`winnt.h`).
const ACCESS_DELETE: u32 = 0x0001_0000;
/// `FILE_NAMED_STREAMS` volume flag (`winnt.h`).
const FILE_NAMED_STREAMS_FLAG: u32 = 0x0004_0000;
/// Maximum reparse point buffer size on Windows (16 KiB).
const MAX_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;
/// `SYMLINK_FLAG_RELATIVE` in `REPARSE_DATA_BUFFER.SymbolicLinkReparseBuffer.Flags`.
const SYMLINK_FLAG_RELATIVE: u32 = 1;
/// `FILE_RENAME_FLAG_*` constants from `winbase.h` for `FileRenameInfoEx`.
const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x0000_0001;
const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x0000_0002;
const FILE_RENAME_FLAG_IGNORE_READONLY_ATTRIBUTE: u32 = 0x0000_0040;

pub const FILE_ATTRIBUTE_READONLY: u32 = 0x0001;
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
pub const FILE_ATTRIBUTE_ENCRYPTED: u32 = 0x4000;

/// Bit 29 of a Windows reparse tag (`IsReparseTagNameSurrogate` macro in `winnt.h`).
pub const REPARSE_TAG_NAME_SURROGATE_BIT: u32 = 0x2000_0000;
/// Junction / volume mount point tag (`IO_REPARSE_TAG_MOUNT_POINT`).
pub const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
/// Symbolic link tag (`IO_REPARSE_TAG_SYMLINK`).
pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// Classification of a file/directory's reparse point read from an open handle (§3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReparseKind {
    /// Not a reparse point.
    None,
    /// Reparse point without the name-surrogate bit (e.g. cloud placeholder, dedup, WOF).
    /// Describes storage rather than redirection; treated as an ordinary file/folder.
    NonSurrogate(u32),
    /// Symbolic link (`IO_REPARSE_TAG_SYMLINK`).
    Symlink,
    /// Junction or volume mount point (`IO_REPARSE_TAG_MOUNT_POINT`).
    MountPoint,
    /// Any other reparse tag with the name-surrogate bit (bit 29) set. Never traversed.
    UnknownSurrogate(u32),
}

impl ReparseKind {
    #[inline]
    pub const fn is_name_surrogate(self) -> bool {
        matches!(
            self,
            Self::Symlink | Self::MountPoint | Self::UnknownSurrogate(_)
        )
    }
}

/// Classifies `(attrs, reparse_tag)` strictly by `FILE_ATTRIBUTE_REPARSE_POINT` and bit 29.
#[inline]
pub const fn classify_reparse_tag(attrs: u32, tag: u32) -> ReparseKind {
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0 {
        return ReparseKind::None;
    }
    if (tag & REPARSE_TAG_NAME_SURROGATE_BIT) == 0 {
        return ReparseKind::NonSurrogate(tag);
    }
    match tag {
        IO_REPARSE_TAG_SYMLINK => ReparseKind::Symlink,
        IO_REPARSE_TAG_MOUNT_POINT => ReparseKind::MountPoint,
        other => ReparseKind::UnknownSurrogate(other),
    }
}

/// Attributes and reparse tag read directly from an open handle (`FileAttributeTagInfo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttributeTagInfo {
    pub attrs: u32,
    pub reparse_tag: u32,
}

impl AttributeTagInfo {
    #[inline]
    pub const fn is_dir(&self) -> bool {
        (self.attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
    }

    #[inline]
    pub const fn is_encrypted(&self) -> bool {
        (self.attrs & FILE_ATTRIBUTE_ENCRYPTED) != 0
    }

    #[inline]
    pub const fn is_readonly(&self) -> bool {
        (self.attrs & FILE_ATTRIBUTE_READONLY) != 0
    }

    #[inline]
    pub const fn reparse_kind(&self) -> ReparseKind {
        classify_reparse_tag(self.attrs, self.reparse_tag)
    }
}

/// Stable file identity queried from an open handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    pub volume_serial: u64,
    pub file_id: [u8; 16],
    /// 64-bit NTFS file index (matches `FILE_ID_BOTH_DIR_INFO.FileId` when non-zero).
    pub file_index_64: u64,
    pub attrs: u32,
    pub n_links: u32,
}

/// Timestamps and attributes from `FILE_BASIC_INFO`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BasicFileInfo {
    pub creation_time: i64,
    pub last_access_time: i64,
    pub last_write_time: i64,
    pub change_time: i64,
    pub attrs: u32,
}

/// Whether the volume containing an open handle supports NTFS named alternate data streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeStreamSupport {
    /// Volume reports `FILE_NAMED_STREAMS` (e.g. NTFS / ReFS).
    Supported,
    /// Volume explicitly reports no `FILE_NAMED_STREAMS` (e.g. FAT32 / exFAT).
    Unsupported,
    /// Volume capabilities could not be queried.
    Unknown,
}

/// One stream reported by `GetFileInformationByHandleEx(FileStreamInfo)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamInfo {
    pub name: Vec<u16>,
    pub size: u64,
}

/// One child entry returned by `list_dir_children_with_ids`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirChildInfo {
    pub name: Vec<u16>,
    pub attrs: u32,
    pub reparse_tag: u32,
    pub size: u64,
    pub file_id: i64,
}

/// Parsed symlink target from `FSCTL_GET_REPARSE_POINT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymlinkTarget {
    pub target: Vec<u16>,
    pub is_relative: bool,
}

/// Access profile for opening handles in file operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAccess {
    /// Hold a directory open for listing and relative opens.
    DirHold,
    /// Hold a directory open for listing, relative opens, and bottom-up deletion.
    DirHoldDelete,
    /// Destination directory: create children and rename temp files into it.
    DirCreateWrite,
    /// Read a source file's data and metadata.
    FileRead,
    /// Open a cross-volume move source file for read + delete (+ attribute clear if allowed).
    FileMoveSource,
    /// Open a file/link for deletion (+ attribute clear if allowed).
    FileDeleteOnly,
    /// Exclusive temp destination file: read, write, metadata, rename/delete.
    FileReadWriteDelete,
    /// Read an alternate data stream.
    StreamRead,
    /// Write & verify an alternate data stream.
    StreamWrite,
    /// Read reparse data from a link handle.
    ReparseRead,
    /// Create a junction and set reparse data / delete on failure.
    ReparseWriteDelete,
}

impl OpenAccess {
    fn rights(self) -> FILE_ACCESS_RIGHTS {
        let raw = match self {
            Self::DirHold => FILE_LIST_DIRECTORY.0 | FILE_READ_ATTRIBUTES.0 | SYNCHRONIZE.0,
            Self::DirHoldDelete => {
                FILE_LIST_DIRECTORY.0
                    | FILE_READ_ATTRIBUTES.0
                    | FILE_WRITE_ATTRIBUTES.0
                    | ACCESS_DELETE
                    | SYNCHRONIZE.0
            }
            Self::DirCreateWrite => {
                FILE_LIST_DIRECTORY.0
                    | FILE_ADD_FILE.0
                    | FILE_ADD_SUBDIRECTORY.0
                    | FILE_READ_ATTRIBUTES.0
                    | SYNCHRONIZE.0
            }
            Self::FileRead => FILE_READ_DATA.0 | FILE_READ_ATTRIBUTES.0 | SYNCHRONIZE.0,
            Self::FileMoveSource => {
                FILE_READ_DATA.0
                    | FILE_READ_ATTRIBUTES.0
                    | FILE_WRITE_ATTRIBUTES.0
                    | ACCESS_DELETE
                    | SYNCHRONIZE.0
            }
            Self::FileDeleteOnly => {
                FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0 | ACCESS_DELETE | SYNCHRONIZE.0
            }
            Self::FileReadWriteDelete => {
                FILE_READ_DATA.0
                    | FILE_WRITE_DATA.0
                    | FILE_READ_ATTRIBUTES.0
                    | FILE_WRITE_ATTRIBUTES.0
                    | ACCESS_DELETE
                    | SYNCHRONIZE.0
            }
            Self::StreamRead => FILE_READ_DATA.0 | FILE_READ_ATTRIBUTES.0 | SYNCHRONIZE.0,
            Self::StreamWrite => {
                FILE_READ_DATA.0
                    | FILE_WRITE_DATA.0
                    | FILE_READ_ATTRIBUTES.0
                    | FILE_WRITE_ATTRIBUTES.0
                    | SYNCHRONIZE.0
            }
            Self::ReparseRead => FILE_READ_ATTRIBUTES.0 | SYNCHRONIZE.0,
            Self::ReparseWriteDelete => {
                FILE_READ_ATTRIBUTES.0
                    | FILE_WRITE_ATTRIBUTES.0
                    | FILE_WRITE_DATA.0
                    | ACCESS_DELETE
                    | SYNCHRONIZE.0
            }
        };
        FILE_ACCESS_RIGHTS(raw)
    }

    /// Fallback access without `FILE_WRITE_ATTRIBUTES` when an ACL allows `DELETE` but not
    /// modifying attributes (clearing read-only still fails cleanly if needed).
    fn fallback_without_write_attrs(self) -> Option<FILE_ACCESS_RIGHTS> {
        match self {
            Self::DirHoldDelete => Some(FILE_ACCESS_RIGHTS(
                FILE_LIST_DIRECTORY.0 | FILE_READ_ATTRIBUTES.0 | ACCESS_DELETE | SYNCHRONIZE.0,
            )),
            Self::FileMoveSource => Some(FILE_ACCESS_RIGHTS(
                FILE_READ_DATA.0 | FILE_READ_ATTRIBUTES.0 | ACCESS_DELETE | SYNCHRONIZE.0,
            )),
            Self::FileDeleteOnly => Some(FILE_ACCESS_RIGHTS(
                FILE_READ_ATTRIBUTES.0 | ACCESS_DELETE | SYNCHRONIZE.0,
            )),
            _ => None,
        }
    }
}

/// Share mode for file-operation handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareMode {
    /// Exclusive (no sharing) — used for newly created temp files.
    None,
    /// `FILE_SHARE_READ` only — locks source file against writes, renames, and deletes.
    ReadOnly,
    /// `FILE_SHARE_READ | FILE_SHARE_DELETE` — used for named streams opened alongside a parent
    /// file handle that holds `DELETE` + `ShareMode::ReadOnly` (the parent handle still blocks all
    /// external deletes on the FCB while this handle blocks all writes to the stream).
    ReadDelete,
    /// `FILE_SHARE_READ | FILE_SHARE_WRITE` (NO `FILE_SHARE_DELETE`) — pins held ancestor dirs.
    ReadWrite,
    /// `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`.
    All,
}

impl ShareMode {
    fn to_win(self) -> FILE_SHARE_MODE {
        match self {
            Self::None => FILE_SHARE_MODE(0),
            Self::ReadOnly => FILE_SHARE_READ,
            Self::ReadDelete => FILE_SHARE_READ | FILE_SHARE_DELETE,
            Self::ReadWrite => FILE_SHARE_READ | FILE_SHARE_WRITE,
            Self::All => FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        }
    }
}

/// Streaming SHA-256 through Windows CNG (`BCRYPT_SHA256_ALG_HANDLE`, no provider to open).
pub struct Sha256(windows::Win32::Security::Cryptography::BCRYPT_HASH_HANDLE);

impl Sha256 {
    pub fn new() -> Result<Self, WinError> {
        use windows::Win32::Security::Cryptography::{
            BCRYPT_HASH_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCryptCreateHash,
        };
        let mut h = BCRYPT_HASH_HANDLE::default();
        // SAFETY: the pseudo-handle needs no open; CNG allocates the hash object itself.
        let st = unsafe { BCryptCreateHash(BCRYPT_SHA256_ALG_HANDLE, &mut h, None, None, 0) };
        if st.is_err() {
            return Err(ntstatus_to_win_error(st));
        }
        Ok(Self(h))
    }

    pub fn update(&mut self, data: &[u8]) -> Result<(), WinError> {
        // SAFETY: `self.0` is a live hash handle; each chunk fits the API's `u32` length.
        for chunk in data.chunks(u32::MAX as usize) {
            let st =
                unsafe { windows::Win32::Security::Cryptography::BCryptHashData(self.0, chunk, 0) };
            if st.is_err() {
                return Err(ntstatus_to_win_error(st));
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<[u8; 32], WinError> {
        let mut out = [0u8; 32];
        // SAFETY: `self.0` is a live hash handle; `out` is exactly the SHA-256 digest size.
        let st = unsafe {
            windows::Win32::Security::Cryptography::BCryptFinishHash(self.0, &mut out, 0)
        };
        if st.is_err() {
            return Err(ntstatus_to_win_error(st));
        }
        Ok(out)
    }
}

impl Drop for Sha256 {
    fn drop(&mut self) {
        // SAFETY: `self.0` was created by `BCryptCreateHash` and is destroyed exactly once.
        let _ = unsafe { windows::Win32::Security::Cryptography::BCryptDestroyHash(self.0) };
    }
}

fn ntstatus_to_win_error(status: NTSTATUS) -> WinError {
    // SAFETY: `RtlNtStatusToDosError` has no preconditions.
    let dos = unsafe { RtlNtStatusToDosError(status) };
    if dos == ERROR_MR_MID_NOT_FOUND.0 {
        WinError(status.0 as u32)
    } else {
        WinError(dos)
    }
}

/// Validates that `name` is a single relative child component (no separators, NUL, `.`, or `..`).
pub fn validate_single_child_name(name: &[u16]) -> Result<(), WinError> {
    if name.is_empty()
        || name == [b'.' as u16]
        || name == [b'.' as u16, b'.' as u16]
        || name.len() * 2 > u16::MAX as usize
    {
        return Err(WinError(ERROR_INVALID_NAME.0));
    }
    if name
        .iter()
        .any(|&c| c == 0 || c == b'\\' as u16 || c == b'/' as u16)
    {
        return Err(WinError(ERROR_INVALID_NAME.0));
    }
    Ok(())
}

/// Validates a relative alternate data stream name (must start with `:`, no separators or NUL).
fn validate_relative_stream_name(stream_name: &[u16]) -> Result<(), WinError> {
    if stream_name.len() < 2
        || stream_name[0] != b':' as u16
        || stream_name.len() * 2 > u16::MAX as usize
    {
        return Err(WinError(ERROR_INVALID_NAME.0));
    }
    if stream_name
        .iter()
        .any(|&c| c == 0 || c == b'\\' as u16 || c == b'/' as u16)
    {
        return Err(WinError(ERROR_INVALID_NAME.0));
    }
    Ok(())
}

fn nt_create_relative_raw(
    parent: &WinHandle,
    name: &[u16],
    desired_access: FILE_ACCESS_RIGHTS,
    share_access: FILE_SHARE_MODE,
    disposition: NTCREATEFILE_CREATE_DISPOSITION,
    options: NTCREATEFILE_CREATE_OPTIONS,
    file_attrs: FILE_FLAGS_AND_ATTRIBUTES,
) -> Result<WinHandle, WinError> {
    let byte_len =
        u16::try_from(name.len().saturating_mul(2)).map_err(|_| WinError(ERROR_INVALID_NAME.0))?;
    let mut uname = UNICODE_STRING {
        Length: byte_len,
        MaximumLength: byte_len,
        Buffer: PWSTR(name.as_ptr() as *mut u16),
    };
    let oa = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw(),
        ObjectName: &mut uname,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: std::ptr::null_mut(),
        SecurityQualityOfService: std::ptr::null_mut(),
    };
    let mut iosb = IO_STATUS_BLOCK::default();
    let mut raw = HANDLE::default();
    // SAFETY: `parent` is a valid open handle, `uname` points to `name` for the duration of the
    // synchronous `NtCreateFile` call, and `raw` is wrapped in `WinHandle` immediately on success.
    let status = unsafe {
        NtCreateFile(
            &mut raw,
            desired_access,
            &oa,
            &mut iosb,
            None,
            file_attrs,
            share_access,
            disposition,
            options,
            None,
            0,
        )
    };
    if status.0 < 0 {
        return Err(ntstatus_to_win_error(status));
    }
    // SAFETY: `NtCreateFile` succeeded and returned a freshly owned handle.
    unsafe { WinHandle::from_raw(raw) }
}

/// Opens a root item WITHOUT following links (`FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS`).
pub fn open_root_no_follow(
    extended_path: &WideCStr,
    access: OpenAccess,
    share: ShareMode,
    unbuffered: bool,
) -> Result<WinHandle, WinError> {
    let mut flags = FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS;
    if unbuffered {
        flags |= FILE_FLAG_NO_BUFFERING;
    }
    let attempt = |rights: FILE_ACCESS_RIGHTS| -> Result<WinHandle, WinError> {
        // SAFETY: `extended_path` is validated NUL-terminated UTF-16; returned handle is wrapped.
        let raw = unsafe {
            CreateFileW(
                extended_path.as_pcwstr(),
                rights.0,
                share.to_win(),
                None,
                OPEN_EXISTING,
                flags,
                None,
            )
        }
        .map_err(|e| WinError::from_windows(&e))?;
        // SAFETY: `CreateFileW` returned a freshly owned handle.
        unsafe { WinHandle::from_raw(raw) }
    };

    match attempt(access.rights()) {
        Ok(h) => Ok(h),
        Err(err) if err.code() == ERROR_ACCESS_DENIED.0 => {
            if let Some(fb) = access.fallback_without_write_attrs() {
                attempt(fb)
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

/// Opens an existing directory (resolving the root path itself once, e.g. for a destination pane
/// root) and pins it with `share`. Children below it are always opened relatively with
/// `FILE_OPEN_REPARSE_POINT`.
pub fn open_existing_dir_follow(
    extended_path: &WideCStr,
    access: OpenAccess,
    share: ShareMode,
) -> Result<WinHandle, WinError> {
    // SAFETY: `extended_path` is validated NUL-terminated UTF-16.
    let raw = unsafe {
        CreateFileW(
            extended_path.as_pcwstr(),
            access.rights().0,
            share.to_win(),
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .map_err(|e| WinError::from_windows(&e))?;
    // SAFETY: `CreateFileW` succeeded and returned a freshly owned handle.
    unsafe { WinHandle::from_raw(raw) }
}

/// Opens an existing child relative to a verified parent handle using `NtCreateFile` with
/// `FILE_OPEN_REPARSE_POINT` (never traverses links or resolves path strings).
pub fn open_relative_existing(
    parent: &WinHandle,
    child_name: &[u16],
    access: OpenAccess,
    share: ShareMode,
    unbuffered: bool,
) -> Result<WinHandle, WinError> {
    validate_single_child_name(child_name)?;
    let mut opts =
        FILE_OPEN_REPARSE_POINT | FILE_OPEN_FOR_BACKUP_INTENT | FILE_SYNCHRONOUS_IO_NONALERT;
    if unbuffered {
        opts |= FILE_NO_INTERMEDIATE_BUFFERING;
    }
    match nt_create_relative_raw(
        parent,
        child_name,
        access.rights(),
        share.to_win(),
        FILE_OPEN,
        opts,
        FILE_FLAGS_AND_ATTRIBUTES(0),
    ) {
        Ok(h) => Ok(h),
        Err(err) if err.code() == ERROR_ACCESS_DENIED.0 => {
            if let Some(fb) = access.fallback_without_write_attrs() {
                nt_create_relative_raw(
                    parent,
                    child_name,
                    fb,
                    share.to_win(),
                    FILE_OPEN,
                    opts,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                )
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

/// Opens an existing alternate data stream (`:name:$DATA`) relative to a held file handle.
pub fn open_relative_stream_existing(
    file_handle: &WinHandle,
    stream_name: &[u16],
    access: OpenAccess,
    share: ShareMode,
) -> Result<WinHandle, WinError> {
    validate_relative_stream_name(stream_name)?;
    nt_create_relative_raw(
        file_handle,
        stream_name,
        access.rights(),
        share.to_win(),
        FILE_OPEN,
        FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
        FILE_FLAGS_AND_ATTRIBUTES(0),
    )
}

/// Creates a brand-new file exclusively (`FILE_CREATE`) relative to a verified parent handle.
/// Fails with `ERROR_ALREADY_EXISTS` / `ERROR_FILE_EXISTS` if the name already exists.
pub fn create_relative_file_exclusive(
    parent: &WinHandle,
    child_name: &[u16],
    access: OpenAccess,
    share: ShareMode,
    unbuffered: bool,
) -> Result<WinHandle, WinError> {
    validate_single_child_name(child_name)?;
    let mut opts = FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT;
    if unbuffered {
        opts |= FILE_NO_INTERMEDIATE_BUFFERING;
    }
    nt_create_relative_raw(
        parent,
        child_name,
        access.rights(),
        share.to_win(),
        FILE_CREATE,
        opts,
        FILE_ATTRIBUTE_NORMAL,
    )
}

/// Creates a brand-new alternate data stream exclusively (`FILE_CREATE`) on a held file handle.
pub fn create_relative_stream_exclusive(
    file_handle: &WinHandle,
    stream_name: &[u16],
    access: OpenAccess,
    share: ShareMode,
) -> Result<WinHandle, WinError> {
    validate_relative_stream_name(stream_name)?;
    nt_create_relative_raw(
        file_handle,
        stream_name,
        access.rights(),
        share.to_win(),
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
        FILE_ATTRIBUTE_NORMAL,
    )
}

/// Creates a brand-new directory exclusively (`FILE_CREATE`) relative to a verified parent handle.
pub fn create_relative_dir_exclusive(
    parent: &WinHandle,
    child_name: &[u16],
    access: OpenAccess,
    share: ShareMode,
) -> Result<WinHandle, WinError> {
    validate_single_child_name(child_name)?;
    nt_create_relative_raw(
        parent,
        child_name,
        access.rights(),
        share.to_win(),
        FILE_CREATE,
        FILE_DIRECTORY_FILE
            | FILE_OPEN_REPARSE_POINT
            | FILE_OPEN_FOR_BACKUP_INTENT
            | FILE_SYNCHRONOUS_IO_NONALERT,
        FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_DIRECTORY),
    )
}

/// Creates a directory via `CreateDirectoryW`.
pub fn create_directory(extended_path: &WideCStr) -> Result<(), WinError> {
    // SAFETY: `extended_path` is validated NUL-terminated UTF-16.
    unsafe { CreateDirectoryW(extended_path.as_pcwstr(), None) }
        .map_err(|e| WinError::from_windows(&e))
}

/// Safely deletes an exclusively owned directory subtree strictly relative to `dir_handle`,
/// never following name-surrogate reparse points, and marks `dir_handle` itself for deletion.
pub fn delete_owned_dir_tree_by_handle(dir_handle: WinHandle) -> Result<(), WinError> {
    fn delete_children(parent: &WinHandle) -> Result<(), WinError> {
        let cancel = AtomicBool::new(false);
        let children = list_dir_children_with_ids(parent, &cancel)?;
        for child in children {
            let child_h = open_relative_existing(
                parent,
                &child.name,
                OpenAccess::DirHoldDelete,
                ShareMode::ReadWrite,
                false,
            )?;
            let tag = query_attribute_tag(&child_h)?;
            if tag.is_dir() && !tag.reparse_kind().is_name_surrogate() {
                delete_children(&child_h)?;
            }
            delete_by_handle_posix(&child_h)?;
        }
        Ok(())
    }

    let tag = query_attribute_tag(&dir_handle)?;
    if tag.is_dir() && !tag.reparse_kind().is_name_surrogate() {
        delete_children(&dir_handle)?;
    }
    delete_by_handle_posix(&dir_handle)
}

/// Queries `FILE_ATTRIBUTE_TAG_INFO` directly from an open handle (§3 reparse classification).
pub fn query_attribute_tag(handle: &WinHandle) -> Result<AttributeTagInfo, WinError> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: `handle` is valid; `info` matches `FileAttributeTagInfo`.
    unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw(),
            FileAttributeTagInfo,
            (&mut info as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    }
    .map_err(|e| WinError::from_windows(&e))?;
    Ok(AttributeTagInfo {
        attrs: info.FileAttributes,
        reparse_tag: info.ReparseTag,
    })
}

/// Queries stable file identity (volume serial, 128-bit/64-bit file ID, attributes, link count).
pub fn query_file_identity(handle: &WinHandle) -> Result<FileIdentity, WinError> {
    let mut by_h = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is valid; `by_h` is a valid stack struct.
    unsafe { GetFileInformationByHandle(handle.as_raw(), &mut by_h) }
        .map_err(|e| WinError::from_windows(&e))?;
    let file_index_64 = ((by_h.nFileIndexHigh as u64) << 32) | (by_h.nFileIndexLow as u64);

    let mut id128 = FILE_ID_INFO::default();
    // SAFETY: `handle` is valid; `id128` matches `FileIdInfo`.
    let has_id128 = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw(),
            FileIdInfo,
            (&mut id128 as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .is_ok();

    if has_id128 {
        Ok(FileIdentity {
            volume_serial: id128.VolumeSerialNumber,
            file_id: id128.FileId.Identifier,
            file_index_64,
            attrs: by_h.dwFileAttributes,
            n_links: by_h.nNumberOfLinks,
        })
    } else {
        let mut fallback = [0u8; 16];
        fallback[..8].copy_from_slice(&file_index_64.to_le_bytes());
        Ok(FileIdentity {
            volume_serial: u64::from(by_h.dwVolumeSerialNumber),
            file_id: fallback,
            file_index_64,
            attrs: by_h.dwFileAttributes,
            n_links: by_h.nNumberOfLinks,
        })
    }
}

/// Returns the `\\?\Volume{GUID}\` prefix for an open handle if available.
pub fn query_volume_guid_prefix(handle: &WinHandle) -> Option<Vec<u16>> {
    let mut buf = vec![0u16; 256];
    loop {
        // SAFETY: `handle` is valid and `buf` is writable UTF-16 storage.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                handle.as_raw(),
                &mut buf,
                GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_GUID.0),
            )
        } as usize;
        if n == 0 {
            return None;
        }
        if n < buf.len() {
            buf.truncate(n);
            break;
        }
        buf.resize(n + 1, 0);
    }
    // Expect `\\?\Volume{...}\...` -> slice up to and including the closing `}\`.
    let prefix: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let rest = buf.strip_prefix(&prefix)?;
    let slash = rest.iter().position(|&c| c == b'\\' as u16)?;
    Some(buf[..prefix.len() + slash + 1].to_vec())
}

/// Decides whether two open handles reside on the exact same volume (§3 Move).
pub fn same_volume(a: &WinHandle, b: &WinHandle) -> Result<bool, WinError> {
    let id_a = query_file_identity(a)?;
    let id_b = query_file_identity(b)?;
    if id_a.volume_serial != id_b.volume_serial {
        return Ok(false);
    }
    if let (Some(va), Some(vb)) = (query_volume_guid_prefix(a), query_volume_guid_prefix(b)) {
        return Ok(crate::text::equals_ignore_case(&va, &vb));
    }
    Ok(true)
}

/// Queries whether the volume backing `handle` supports named alternate data streams.
pub fn query_volume_stream_support(handle: &WinHandle) -> VolumeStreamSupport {
    let mut flags = 0u32;
    // SAFETY: `handle` is valid; null optional buffers are documented by Win32.
    let res = unsafe {
        GetVolumeInformationByHandleW(handle.as_raw(), None, None, None, Some(&mut flags), None)
    };
    match res {
        Ok(()) => {
            if (flags & FILE_NAMED_STREAMS_FLAG) != 0 {
                VolumeStreamSupport::Supported
            } else {
                VolumeStreamSupport::Unsupported
            }
        }
        Err(_) => VolumeStreamSupport::Unknown,
    }
}

/// Queries `FILE_BASIC_INFO` (`CreationTime`, `LastAccessTime`, `LastWriteTime`, `ChangeTime`, `FileAttributes`).
pub fn query_basic_info(handle: &WinHandle) -> Result<BasicFileInfo, WinError> {
    let mut info = FILE_BASIC_INFO::default();
    // SAFETY: `handle` is valid; `info` matches `FileBasicInfo`.
    unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw(),
            FileBasicInfo,
            (&mut info as *mut FILE_BASIC_INFO).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    }
    .map_err(|e| WinError::from_windows(&e))?;
    Ok(BasicFileInfo {
        creation_time: info.CreationTime,
        last_access_time: info.LastAccessTime,
        last_write_time: info.LastWriteTime,
        change_time: info.ChangeTime,
        attrs: info.FileAttributes,
    })
}

/// Updates timestamps and/or attributes on an open handle via `SetFileInformationByHandle(FileBasicInfo)`.
pub fn set_basic_info(handle: &WinHandle, info: &BasicFileInfo) -> Result<(), WinError> {
    let raw = FILE_BASIC_INFO {
        CreationTime: info.creation_time,
        LastAccessTime: info.last_access_time,
        LastWriteTime: info.last_write_time,
        ChangeTime: info.change_time,
        FileAttributes: info.attrs,
    };
    // SAFETY: `handle` is valid; `raw` matches `FileBasicInfo`.
    unsafe {
        SetFileInformationByHandle(
            handle.as_raw(),
            FileBasicInfo,
            (&raw as *const FILE_BASIC_INFO).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    }
    .map_err(|e| WinError::from_windows(&e))
}

/// Queries the exact logical size in bytes of an open file or stream handle.
pub fn query_file_size(handle: &WinHandle) -> Result<u64, WinError> {
    let mut sz = 0i64;
    // SAFETY: `handle` is valid; `sz` is a valid stack pointer.
    unsafe { GetFileSizeEx(handle.as_raw(), &mut sz) }.map_err(|e| WinError::from_windows(&e))?;
    Ok(sz.max(0) as u64)
}

/// True when the file behind `handle` was deleted (delete-pending or no links left).
pub fn query_is_deleted(handle: &WinHandle) -> Result<bool, WinError> {
    use windows::Win32::Storage::FileSystem::{FILE_STANDARD_INFO, FileStandardInfo};
    let mut info = FILE_STANDARD_INFO::default();
    // SAFETY: `handle` is valid; `info` matches `FileStandardInfo`.
    unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw(),
            FileStandardInfo,
            (&mut info as *mut FILE_STANDARD_INFO).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    }
    .map_err(|e| WinError::from_windows(&e))?;
    Ok(info.DeletePending != 0 || info.NumberOfLinks == 0)
}

/// Number of names (hard links) the object open as `handle` currently has.
pub fn query_link_count(handle: &WinHandle) -> Result<u32, WinError> {
    use windows::Win32::Storage::FileSystem::{FILE_STANDARD_INFO, FileStandardInfo};
    let mut info = FILE_STANDARD_INFO::default();
    // SAFETY: `handle` is valid; `info` matches `FileStandardInfo`.
    unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw(),
            FileStandardInfo,
            (&mut info as *mut FILE_STANDARD_INFO).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    }
    .map_err(|e| WinError::from_windows(&e))?;
    Ok(info.NumberOfLinks)
}

/// Sets the logical end-of-file position via `FileEndOfFileInfo` (works even on `NO_BUFFERING` handles).
pub fn set_end_of_file(handle: &WinHandle, size: u64) -> Result<(), WinError> {
    let info = FILE_END_OF_FILE_INFO {
        EndOfFile: i64::try_from(size).map_err(|_| WinError(ERROR_INVALID_PARAMETER.0))?,
    };
    // SAFETY: `handle` is valid; `info` matches `FileEndOfFileInfo`.
    unsafe {
        SetFileInformationByHandle(
            handle.as_raw(),
            FileEndOfFileInfo,
            (&info as *const FILE_END_OF_FILE_INFO).cast(),
            size_of::<FILE_END_OF_FILE_INFO>() as u32,
        )
    }
    .map_err(|e| WinError::from_windows(&e))
}

/// Flushes buffered writes to the file system on an open handle.
pub fn flush_handle(handle: &WinHandle) -> Result<(), WinError> {
    // SAFETY: `handle` is valid.
    unsafe { FlushFileBuffers(handle.as_raw()) }.map_err(|e| WinError::from_windows(&e))
}

/// Queries the volume's sector size for unbuffered I/O alignment (defaults to 4096).
pub fn query_sector_size(handle: &WinHandle) -> u32 {
    let mut info = FILE_STORAGE_INFO::default();
    // SAFETY: `handle` is valid; `info` matches `FileStorageInfo`.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw(),
            FileStorageInfo,
            (&mut info as *mut FILE_STORAGE_INFO).cast(),
            size_of::<FILE_STORAGE_INFO>() as u32,
        )
    }
    .is_ok();
    if ok {
        let s = info
            .LogicalBytesPerSector
            .max(info.PhysicalBytesPerSectorForAtomicity)
            .max(512);
        if s.is_power_of_two() && s <= 65_536 {
            return s;
        }
    }
    4096
}

/// Enumerates all streams of an open file handle (`FileStreamInfo`).
pub fn enumerate_streams(handle: &WinHandle) -> Result<Vec<StreamInfo>, WinError> {
    let mut cap_u64s = 512usize; // 4 KiB initial buffer
    const MAX_CAP_U64S: usize = (16 * 1024 * 1024) / size_of::<u64>();
    loop {
        let mut buf = vec![0u64; cap_u64s];
        let byte_len = buf.len() * size_of::<u64>();
        // SAFETY: `handle` is valid; `buf` is 8-byte aligned with `byte_len` bytes.
        let res = unsafe {
            GetFileInformationByHandleEx(
                handle.as_raw(),
                FileStreamInfo,
                buf.as_mut_ptr().cast(),
                byte_len as u32,
            )
        };
        match res {
            Ok(()) => {
                let mut out = Vec::new();
                let base = buf.as_ptr().cast::<u8>();
                let name_off = std::mem::offset_of!(FILE_STREAM_INFO, StreamName);
                let mut off = 0usize;
                loop {
                    if off.checked_add(name_off).is_none_or(|end| end > byte_len) {
                        break;
                    }
                    // SAFETY: `off` is 8-byte aligned and within `buf`.
                    let entry = unsafe { &*(base.add(off).cast::<FILE_STREAM_INFO>()) };
                    let name_bytes = entry.StreamNameLength as usize;
                    if name_bytes == 0 && entry.NextEntryOffset == 0 && out.is_empty() {
                        break;
                    }
                    let name_end = off.saturating_add(name_off).saturating_add(name_bytes);
                    if name_end <= byte_len {
                        let units = name_bytes / 2;
                        // SAFETY: `name_end <= byte_len` guarantees all `units` lie inside `buf`.
                        let slice =
                            unsafe { std::slice::from_raw_parts(entry.StreamName.as_ptr(), units) };
                        out.push(StreamInfo {
                            name: slice.to_vec(),
                            size: entry.StreamSize.max(0) as u64,
                        });
                    }
                    if entry.NextEntryOffset == 0 {
                        break;
                    }
                    let step = entry.NextEntryOffset as usize;
                    if !step.is_multiple_of(align_of::<FILE_STREAM_INFO>()) {
                        break;
                    }
                    match off.checked_add(step) {
                        Some(next) if next < byte_len => off = next,
                        _ => break,
                    }
                }
                return Ok(out);
            }
            Err(err) => {
                let code = WinError::from_windows(&err);
                if code.code() == ERROR_HANDLE_EOF.0 {
                    return Ok(Vec::new());
                }
                if (code.code() == ERROR_MORE_DATA.0 || code.code() == ERROR_INSUFFICIENT_BUFFER.0)
                    && cap_u64s < MAX_CAP_U64S
                {
                    cap_u64s = (cap_u64s * 2).min(MAX_CAP_U64S);
                    continue;
                }
                return Err(code);
            }
        }
    }
}

/// Enumerates direct children of an open directory handle, including 64-bit File IDs and reparse
/// tags (`FileIdBothDirectoryInfo`, falling back to `FileFullDirectoryInfo` on volumes without IDs).
pub fn list_dir_children_with_ids(
    dir_handle: &WinHandle,
    cancel: &AtomicBool,
) -> Result<Vec<DirChildInfo>, WinError> {
    let mut buf = vec![0u64; crate::fs::DIR_BUFFER_U64_LEN];
    let byte_len = buf.len() * size_of::<u64>();
    let mut out = Vec::new();
    let mut class = FileIdBothDirectoryRestartInfo;
    let mut use_fallback = false;

    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(WinError(ERROR_OPERATION_ABORTED.0));
        }
        // SAFETY: `dir_handle` is a valid directory handle; `buf` is 8-byte aligned.
        let res = unsafe {
            GetFileInformationByHandleEx(
                dir_handle.as_raw(),
                class,
                buf.as_mut_ptr().cast(),
                byte_len as u32,
            )
        };
        if let Err(err) = res {
            let code = WinError::from_windows(&err);
            if code.code() == ERROR_NO_MORE_FILES.0 {
                return Ok(out);
            }
            if !use_fallback
                && out.is_empty()
                && (code.code() == ERROR_INVALID_PARAMETER.0
                    || code.code() == ERROR_NOT_SUPPORTED.0
                    || code.code() == ERROR_INVALID_FUNCTION.0)
            {
                use_fallback = true;
                class = FileFullDirectoryRestartInfo;
                continue;
            }
            return Err(code);
        }

        let base = buf.as_ptr().cast::<u8>();
        if !use_fallback {
            class = FileIdBothDirectoryInfo;
            let name_off = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
            let mut off = 0usize;
            loop {
                if off.checked_add(name_off).is_none_or(|end| end > byte_len) {
                    break;
                }
                // SAFETY: `off` is 8-byte aligned and within `buf`.
                let info = unsafe { &*(base.add(off).cast::<FILE_ID_BOTH_DIR_INFO>()) };
                let name_bytes = info.FileNameLength as usize;
                let name_end = off.saturating_add(name_off).saturating_add(name_bytes);
                if name_end <= byte_len {
                    // SAFETY: `name_end <= byte_len` guarantees valid UTF-16 slice inside `buf`.
                    let name = unsafe {
                        std::slice::from_raw_parts(info.FileName.as_ptr(), name_bytes / 2)
                    };
                    if name != [b'.' as u16] && name != [b'.' as u16, b'.' as u16] {
                        let reparse_tag =
                            if (info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                                info.EaSize
                            } else {
                                0
                            };
                        out.push(DirChildInfo {
                            name: name.to_vec(),
                            attrs: info.FileAttributes,
                            reparse_tag,
                            size: info.EndOfFile.max(0) as u64,
                            file_id: info.FileId,
                        });
                    }
                }
                if info.NextEntryOffset == 0 {
                    break;
                }
                let step = info.NextEntryOffset as usize;
                if !step.is_multiple_of(align_of::<FILE_ID_BOTH_DIR_INFO>()) {
                    break;
                }
                match off.checked_add(step) {
                    Some(next) if next < byte_len => off = next,
                    _ => break,
                }
            }
        } else {
            class = FileFullDirectoryInfo;
            let name_off = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);
            let mut off = 0usize;
            loop {
                if off.checked_add(name_off).is_none_or(|end| end > byte_len) {
                    break;
                }
                // SAFETY: `off` is 8-byte aligned and within `buf`.
                let info = unsafe { &*(base.add(off).cast::<FILE_FULL_DIR_INFO>()) };
                let name_bytes = info.FileNameLength as usize;
                let name_end = off.saturating_add(name_off).saturating_add(name_bytes);
                if name_end <= byte_len {
                    // SAFETY: `name_end <= byte_len` guarantees valid UTF-16 slice inside `buf`.
                    let name = unsafe {
                        std::slice::from_raw_parts(info.FileName.as_ptr(), name_bytes / 2)
                    };
                    if name != [b'.' as u16] && name != [b'.' as u16, b'.' as u16] {
                        let reparse_tag =
                            if (info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                                info.EaSize
                            } else {
                                0
                            };
                        out.push(DirChildInfo {
                            name: name.to_vec(),
                            attrs: info.FileAttributes,
                            reparse_tag,
                            size: info.EndOfFile.max(0) as u64,
                            file_id: 0,
                        });
                    }
                }
                if info.NextEntryOffset == 0 {
                    break;
                }
                let step = info.NextEntryOffset as usize;
                if !step.is_multiple_of(align_of::<FILE_FULL_DIR_INFO>()) {
                    break;
                }
                match off.checked_add(step) {
                    Some(next) if next < byte_len => off = next,
                    _ => break,
                }
            }
        }
    }
}

/// Synchronously reads up to `buf.len()` bytes from an open file or stream handle.
pub fn read_handle(handle: &WinHandle, buf: &mut [u8]) -> Result<usize, WinError> {
    let mut read = 0u32;
    let slice_len = buf.len().min(u32::MAX as usize);
    // SAFETY: `handle` is valid; `buf[..slice_len]` is writable and `read` is a stack out param.
    unsafe {
        ReadFile(
            handle.as_raw(),
            Some(&mut buf[..slice_len]),
            Some(&mut read),
            None,
        )
    }
    .map_err(|e| WinError::from_windows(&e))?;
    Ok(read as usize)
}

/// Synchronously writes `buf` to an open file or stream handle, returning bytes written.
pub fn write_handle(handle: &WinHandle, buf: &[u8]) -> Result<usize, WinError> {
    let mut written = 0u32;
    let slice_len = buf.len().min(u32::MAX as usize);
    // SAFETY: `handle` is valid; `buf[..slice_len]` is readable and `written` is a stack out param.
    unsafe {
        WriteFile(
            handle.as_raw(),
            Some(&buf[..slice_len]),
            Some(&mut written),
            None,
        )
    }
    .map_err(|e| WinError::from_windows(&e))?;
    Ok(written as usize)
}

/// Seeks an open file or stream handle to an absolute byte `offset`.
pub fn seek_handle(handle: &WinHandle, offset: u64) -> Result<(), WinError> {
    let pos = i64::try_from(offset).map_err(|_| WinError(ERROR_INVALID_PARAMETER.0))?;
    // SAFETY: `handle` is valid.
    unsafe { SetFilePointerEx(handle.as_raw(), pos, None, FILE_BEGIN) }
        .map_err(|e| WinError::from_windows(&e))
}

/// Page/sector-aligned heap buffer for unbuffered (`FILE_NO_INTERMEDIATE_BUFFERING`) I/O.
pub struct AlignedBuffer {
    ptr: NonNull<u8>,
    layout: Layout,
}

// SAFETY: `AlignedBuffer` exclusively owns its heap allocation and holds plain bytes.
unsafe impl Send for AlignedBuffer {}

impl AlignedBuffer {
    /// Allocates a zeroed buffer of `size` bytes aligned to `align` (must be power of two >= 512).
    pub fn new(size: usize, align: usize) -> Result<Self, WinError> {
        let align = align.max(4096);
        let layout = Layout::from_size_align(size.max(align), align)
            .map_err(|_| WinError(ERROR_INVALID_PARAMETER.0))?;
        // SAFETY: `layout` has non-zero size and valid power-of-two alignment.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr =
            NonNull::new(raw).ok_or(WinError(windows::Win32::Foundation::ERROR_OUTOFMEMORY.0))?;
        Ok(Self { ptr, layout })
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` points to `self.layout.size()` initialized bytes owned by `self`.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.layout.size()) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.ptr` points to `self.layout.size()` initialized bytes exclusively owned.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.layout.size()) }
    }
}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated with `self.layout` via `alloc_zeroed`.
        unsafe { dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

/// Deletes the item referenced by `handle` using `FileDispositionInfoEx(DELETE | POSIX_SEMANTICS)`,
/// falling back to classic `FileDispositionInfo` only if the filesystem does not support Ex (§3).
pub fn delete_by_handle_posix(handle: &WinHandle) -> Result<(), WinError> {
    let ex = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
            FILE_DISPOSITION_FLAG_DELETE.0 | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS.0,
        ),
    };
    // SAFETY: `handle` is valid and opened with `DELETE`; `ex` matches `FileDispositionInfoEx`.
    match unsafe {
        SetFileInformationByHandle(
            handle.as_raw(),
            FileDispositionInfoEx,
            (&ex as *const FILE_DISPOSITION_INFO_EX).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    } {
        Ok(()) => Ok(()),
        Err(err) => {
            let code = WinError::from_windows(&err);
            if code.code() == ERROR_INVALID_PARAMETER.0
                || code.code() == ERROR_NOT_SUPPORTED.0
                || code.code() == ERROR_INVALID_FUNCTION.0
            {
                set_delete_pending_classic(handle, true)
            } else {
                Err(code)
            }
        }
    }
}

/// Marks or clears classic delete-pending disposition (`FileDispositionInfo`) on `handle`.
pub fn set_delete_pending_classic(handle: &WinHandle, delete: bool) -> Result<(), WinError> {
    let info = FILE_DISPOSITION_INFO {
        DeleteFile: u8::from(delete),
    };
    // SAFETY: `handle` is valid; `info` matches `FileDispositionInfo`.
    unsafe {
        SetFileInformationByHandle(
            handle.as_raw(),
            FileDispositionInfo,
            (&info as *const FILE_DISPOSITION_INFO).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    }
    .map_err(|e| WinError::from_windows(&e))
}

/// Renames the open `handle` into `dst_parent` as `new_name` via `FileRenameInfoEx` (§3).
///
/// - When `replace_if_exists` is true, passes `FILE_RENAME_FLAG_REPLACE_IF_EXISTS | POSIX_SEMANTICS`
///   (plus `IGNORE_READONLY_ATTRIBUTE` ONLY when `ignore_readonly` is explicitly approved).
/// - When `replace_if_exists` is false, passes `Flags = 0` so an existing destination is NEVER clobbered.
pub fn rename_by_handle_relative(
    handle: &WinHandle,
    dst_parent: &WinHandle,
    new_name: &[u16],
    replace_if_exists: bool,
    ignore_readonly: bool,
) -> Result<(), WinError> {
    validate_single_child_name(new_name)?;
    let name_off = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let name_bytes = new_name.len() * 2;
    let total_bytes = name_off + name_bytes + 2; // include NUL terminator
    let u64_len = total_bytes.div_ceil(size_of::<u64>());
    let mut buf = vec![0u64; u64_len];

    let flags = if replace_if_exists {
        let mut f = FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS;
        if ignore_readonly {
            f |= FILE_RENAME_FLAG_IGNORE_READONLY_ATTRIBUTE;
        }
        f
    } else {
        0
    };

    // SAFETY: `buf` is 8-byte aligned and has space for `FILE_RENAME_INFO` header + `new_name` + NUL.
    unsafe {
        let info = &mut *(buf.as_mut_ptr().cast::<FILE_RENAME_INFO>());
        info.Anonymous.Flags = flags;
        info.RootDirectory = dst_parent.as_raw();
        info.FileNameLength = name_bytes as u32;
        let dst_name = (buf.as_mut_ptr().cast::<u8>()).add(name_off).cast::<u16>();
        std::ptr::copy_nonoverlapping(new_name.as_ptr(), dst_name, new_name.len());
        *dst_name.add(new_name.len()) = 0;
    }

    // Note: Win32 `SetFileInformationByHandle(FileRenameInfoEx)` rejects non-null `RootDirectory`,
    // so we invoke `NtSetInformationFile(FileRenameInformationEx)` directly to rename strictly
    // relative to the verified `dst_parent` handle (zero path resolution).
    let mut iosb = IO_STATUS_BLOCK::default();
    // SAFETY: `handle` and `dst_parent` are valid open handles; `buf` matches `FILE_RENAME_INFO`.
    let status = unsafe {
        NtSetInformationFile(
            handle.as_raw(),
            &mut iosb,
            buf.as_ptr().cast(),
            total_bytes as u32,
            FileRenameInformationEx,
        )
    };
    if status.0 >= 0 {
        return Ok(());
    }
    let code = ntstatus_to_win_error(status);
    if !ignore_readonly
        && (code.code() == ERROR_INVALID_PARAMETER.0
            || code.code() == ERROR_NOT_SUPPORTED.0
            || code.code() == ERROR_INVALID_FUNCTION.0)
    {
        // Fallback to classic `FileRenameInformation` on filesystems without Ex (e.g. FAT32).
        // SAFETY: Rewrites the leading union field of `buf` in place.
        unsafe {
            let info = &mut *(buf.as_mut_ptr().cast::<FILE_RENAME_INFO>());
            info.Anonymous.Flags = 0;
            info.Anonymous.ReplaceIfExists = u8::from(replace_if_exists);
        }
        let mut iosb2 = IO_STATUS_BLOCK::default();
        // SAFETY: `handle` and `dst_parent` are valid; `buf` matches `FILE_RENAME_INFORMATION`.
        let st2 = unsafe {
            NtSetInformationFile(
                handle.as_raw(),
                &mut iosb2,
                buf.as_ptr().cast(),
                total_bytes as u32,
                FileRenameInformation,
            )
        };
        if st2.0 >= 0 {
            Ok(())
        } else {
            Err(ntstatus_to_win_error(st2))
        }
    } else {
        Err(code)
    }
}

/// Adds a hard link named `new_name` in `dst_parent` to the object open as `handle`
/// (`FileLinkInformation`, never replacing an existing name). The link is made to exactly the
/// object behind `handle`; no path is resolved.
pub fn create_hard_link_by_handle(
    handle: &WinHandle,
    dst_parent: &WinHandle,
    new_name: &[u16],
) -> Result<(), WinError> {
    validate_single_child_name(new_name)?;
    // `FILE_LINK_INFORMATION` has the same layout as `FILE_RENAME_INFO`.
    let name_off = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let name_bytes = new_name.len() * 2;
    let total_bytes = name_off + name_bytes + 2;
    let mut buf = vec![0u64; total_bytes.div_ceil(size_of::<u64>())];
    // SAFETY: `buf` is 8-byte aligned and sized for the header + `new_name` + NUL.
    unsafe {
        let info = &mut *(buf.as_mut_ptr().cast::<FILE_RENAME_INFO>());
        info.Anonymous.ReplaceIfExists = 0;
        info.RootDirectory = dst_parent.as_raw();
        info.FileNameLength = name_bytes as u32;
        let dst_name = (buf.as_mut_ptr().cast::<u8>()).add(name_off).cast::<u16>();
        std::ptr::copy_nonoverlapping(new_name.as_ptr(), dst_name, new_name.len());
        *dst_name.add(new_name.len()) = 0;
    }
    let mut iosb = IO_STATUS_BLOCK::default();
    // SAFETY: Valid handles; `buf` matches `FILE_LINK_INFORMATION`.
    let status = unsafe {
        NtSetInformationFile(
            handle.as_raw(),
            &mut iosb,
            buf.as_ptr().cast(),
            total_bytes as u32,
            FileLinkInformation,
        )
    };
    if status.0 >= 0 {
        Ok(())
    } else {
        Err(ntstatus_to_win_error(status))
    }
}

/// Reads the raw `REPARSE_DATA_BUFFER` from an open reparse-point handle (`FSCTL_GET_REPARSE_POINT`).
pub fn get_reparse_point_raw(handle: &WinHandle) -> Result<Vec<u8>, WinError> {
    let mut buf = vec![0u8; MAX_REPARSE_DATA_BUFFER_SIZE];
    let mut returned = 0u32;
    // SAFETY: `handle` is valid; `buf` is a 16 KiB writable buffer.
    unsafe {
        DeviceIoControl(
            handle.as_raw(),
            FSCTL_GET_REPARSE_POINT,
            None,
            0,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            buf.len() as u32,
            Some(&mut returned),
            None,
        )
    }
    .map_err(|e| WinError::from_windows(&e))?;
    buf.truncate((returned as usize).min(buf.len()));
    Ok(buf)
}

/// Applies a raw `REPARSE_DATA_BUFFER` (e.g. junction) to an open empty directory handle.
pub fn set_reparse_point_raw(handle: &WinHandle, data: &[u8]) -> Result<(), WinError> {
    let mut returned = 0u32;
    // SAFETY: `handle` is valid; `data` is readable for `data.len()` bytes.
    unsafe {
        DeviceIoControl(
            handle.as_raw(),
            FSCTL_SET_REPARSE_POINT,
            Some(data.as_ptr().cast::<c_void>()),
            data.len() as u32,
            None,
            0,
            Some(&mut returned),
            None,
        )
    }
    .map_err(|e| WinError::from_windows(&e))
}

/// Parses an `IO_REPARSE_TAG_SYMLINK` `REPARSE_DATA_BUFFER` returned by `get_reparse_point_raw`.
pub fn parse_symlink_reparse_data(buf: &[u8]) -> Result<SymlinkTarget, WinError> {
    // Header (8 bytes) + SymbolicLinkReparseBuffer fixed fields (12 bytes) = 20 bytes.
    if buf.len() < 20 {
        return Err(WinError(ERROR_INVALID_PARAMETER.0));
    }
    let tag = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if tag != IO_REPARSE_TAG_SYMLINK {
        return Err(WinError(ERROR_INVALID_PARAMETER.0));
    }
    let sub_off = u16::from_le_bytes([buf[8], buf[9]]) as usize;
    let sub_len = u16::from_le_bytes([buf[10], buf[11]]) as usize;
    let print_off = u16::from_le_bytes([buf[12], buf[13]]) as usize;
    let print_len = u16::from_le_bytes([buf[14], buf[15]]) as usize;
    let flags = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
    let path_buf = &buf[20..];

    let decode_utf16_slice = |off: usize, len: usize| -> Option<Vec<u16>> {
        if len == 0 || !len.is_multiple_of(2) || off.checked_add(len)? > path_buf.len() {
            return None;
        }
        let bytes = &path_buf[off..off + len];
        let mut out = Vec::with_capacity(len / 2);
        for &chunk in bytes.as_chunks::<2>().0 {
            out.push(u16::from_le_bytes(chunk));
        }
        Some(out)
    };

    let target = if let Some(print) = decode_utf16_slice(print_off, print_len) {
        print
    } else if let Some(sub) = decode_utf16_slice(sub_off, sub_len) {
        // Strip leading NT `\??\` prefix when present.
        let nt_prefix = [b'\\' as u16, b'?' as u16, b'?' as u16, b'\\' as u16];
        sub.strip_prefix(&nt_prefix).unwrap_or(&sub).to_vec()
    } else {
        return Err(WinError(ERROR_INVALID_PARAMETER.0));
    };

    Ok(SymlinkTarget {
        target,
        is_relative: (flags & SYMLINK_FLAG_RELATIVE) != 0,
    })
}

/// Recreates a symbolic link via `CreateSymbolicLinkW` (allowing unprivileged creation when
/// Developer Mode is enabled).
pub fn create_symlink(
    link_path: &WideCStr,
    target: &WideCStr,
    is_dir: bool,
) -> Result<(), WinError> {
    let mut flags = SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE;
    if is_dir {
        flags |= SYMBOLIC_LINK_FLAG_DIRECTORY;
    }
    // SAFETY: Both paths are validated NUL-terminated UTF-16.
    let ok = unsafe { CreateSymbolicLinkW(link_path.as_pcwstr(), target.as_pcwstr(), flags) };
    if ok != 0 {
        Ok(())
    } else {
        Err(WinError::last())
    }
}

/// Builds a valid `IO_REPARSE_TAG_MOUNT_POINT` (junction) `REPARSE_DATA_BUFFER` pointing at `target`.
pub fn build_junction_reparse_data(target_dos_path: &[u16]) -> Result<Vec<u8>, WinError> {
    let nt_prefix = [b'\\' as u16, b'?' as u16, b'?' as u16, b'\\' as u16];
    let ext_prefix = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let clean_print = target_dos_path
        .strip_prefix(&ext_prefix)
        .unwrap_or(target_dos_path);
    let mut sub = Vec::with_capacity(nt_prefix.len() + clean_print.len());
    if clean_print.starts_with(&nt_prefix) {
        sub.extend_from_slice(clean_print);
    } else {
        sub.extend_from_slice(&nt_prefix);
        sub.extend_from_slice(clean_print);
    }
    let sub_len =
        u16::try_from(sub.len().saturating_mul(2)).map_err(|_| WinError(ERROR_INVALID_NAME.0))?;
    let print_off = sub_len
        .checked_add(2)
        .ok_or(WinError(ERROR_INVALID_NAME.0))?;
    let print_len = u16::try_from(clean_print.len().saturating_mul(2))
        .map_err(|_| WinError(ERROR_INVALID_NAME.0))?;
    // MountPointReparseBuffer fixed fields (8 bytes) + sub + NUL + print + NUL.
    let path_bytes = (sub.len() + 1 + clean_print.len() + 1) * 2;
    let data_len = u16::try_from(8 + path_bytes).map_err(|_| WinError(ERROR_INVALID_NAME.0))?;

    let mut out = Vec::with_capacity(8 + data_len as usize);
    out.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    out.extend_from_slice(&0u16.to_le_bytes()); // SubstituteNameOffset
    out.extend_from_slice(&sub_len.to_le_bytes()); // SubstituteNameLength
    out.extend_from_slice(&print_off.to_le_bytes()); // PrintNameOffset
    out.extend_from_slice(&print_len.to_le_bytes()); // PrintNameLength
    for &c in &sub {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    for &c in clean_print {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(out)
}

// =================================================================================================
// Test-only Win32 helpers (guarded by `#[cfg(any(test, feature = "test-helpers"))]`)
// =================================================================================================

/// Creates a directory junction at `link_path` pointing to `target_dos_path` via
/// `FSCTL_SET_REPARSE_POINT` (no admin required).
#[cfg(any(test, feature = "test-helpers"))]
pub fn create_junction(link_path: &WideCStr, target_dos_path: &[u16]) -> Result<(), WinError> {
    create_directory(link_path)?;
    let handle = open_root_no_follow(
        link_path,
        OpenAccess::ReparseWriteDelete,
        ShareMode::All,
        false,
    )?;
    let data = build_junction_reparse_data(target_dos_path)?;
    if let Err(err) = set_reparse_point_raw(&handle, &data) {
        let _ = delete_by_handle_posix(&handle);
        return Err(err);
    }
    Ok(())
}

/// Applies a custom non-Microsoft GUID reparse point with `tag` (e.g. an unknown name-surrogate
/// tag with bit 29 set and bit 31 clear: `0x2000_9999`) to an open empty directory handle.
#[cfg(any(test, feature = "test-helpers"))]
pub fn set_custom_guid_reparse_point(
    handle: &WinHandle,
    tag: u32,
    guid_bytes: [u8; 16],
    payload: &[u8],
) -> Result<(), WinError> {
    let data_len = u16::try_from(payload.len()).map_err(|_| WinError(ERROR_INVALID_PARAMETER.0))?;
    // REPARSE_GUID_DATA_BUFFER: tag(4) + data_len(2) + reserved(2) + guid(16) + payload.
    let mut buf = Vec::with_capacity(24 + payload.len());
    buf.extend_from_slice(&tag.to_le_bytes());
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&guid_bytes);
    buf.extend_from_slice(payload);
    set_reparse_point_raw(handle, &buf)
}

/// Creates a hard link (`CreateHardLinkW`) for the hard-link overwrite acceptance test.
#[cfg(any(test, feature = "test-helpers"))]
pub fn create_hard_link(new_link: &WideCStr, existing_file: &WideCStr) -> Result<(), WinError> {
    use windows::Win32::Storage::FileSystem::CreateHardLinkW;
    // SAFETY: Both paths are validated NUL-terminated UTF-16.
    unsafe { CreateHardLinkW(new_link.as_pcwstr(), existing_file.as_pcwstr(), None) }
        .map_err(|e| WinError::from_windows(&e))
}

/// Encrypts a file with EFS (`EncryptFileW`) for the EFS acceptance test.
#[cfg(any(test, feature = "test-helpers"))]
pub fn encrypt_file(path: &WideCStr) -> Result<(), WinError> {
    use windows::Win32::Storage::FileSystem::EncryptFileW;
    // SAFETY: `path` is validated NUL-terminated UTF-16.
    unsafe { EncryptFileW(path.as_pcwstr()) }.map_err(|e| WinError::from_windows(&e))
}

/// Marks an open file sparse (`FSCTL_SET_SPARSE`) and sets its logical size without consuming disk
/// space (used to trigger real Recycle Bin size-limit nuke warnings in integration tests).
#[cfg(any(test, feature = "test-helpers"))]
pub fn set_sparse_file_size(handle: &WinHandle, logical_size: u64) -> Result<(), WinError> {
    use windows::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    let mut returned = 0u32;
    // SAFETY: `handle` is a valid writable file handle.
    unsafe {
        DeviceIoControl(
            handle.as_raw(),
            FSCTL_SET_SPARSE,
            None,
            0,
            None,
            0,
            Some(&mut returned),
            None,
        )
    }
    .map_err(|e| WinError::from_windows(&e))?;
    set_end_of_file(handle, logical_size)
}

/// Returns `true` if the current process token is elevated (Administrator).
#[cfg(any(test, feature = "test-helpers"))]
pub fn is_process_elevated() -> bool {
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut raw_tok = HANDLE::default();
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle; returned token is wrapped in `WinHandle`.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_tok) }.is_err() {
        return false;
    }
    // SAFETY: `OpenProcessToken` succeeded and returned an owned handle.
    let Ok(tok) = (unsafe { WinHandle::from_raw(raw_tok) }) else {
        return false;
    };
    let mut elev = TOKEN_ELEVATION::default();
    let mut out_len = 0u32;
    // SAFETY: `tok` is valid; `elev` matches `TokenElevation`.
    let ok = unsafe {
        GetTokenInformation(
            tok.as_raw(),
            TokenElevation,
            Some((&mut elev as *mut TOKEN_ELEVATION).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut out_len,
        )
    }
    .is_ok();
    ok && elev.TokenIsElevated != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WideCString;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("qx-fops-win-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    fn ext_wide(p: &std::path::Path) -> WideCString {
        WideCString::new(&format!(r"\\?\{}", p.display())).unwrap()
    }

    #[test]
    fn reparse_tag_classifier_covers_all_known_tags_and_surrogate_bit() {
        // Non-reparse point ignores any tag bits.
        assert_eq!(
            classify_reparse_tag(0x20, IO_REPARSE_TAG_SYMLINK),
            ReparseKind::None
        );
        // Known name surrogates.
        assert_eq!(
            classify_reparse_tag(FILE_ATTRIBUTE_REPARSE_POINT, IO_REPARSE_TAG_SYMLINK),
            ReparseKind::Symlink
        );
        assert!(
            classify_reparse_tag(FILE_ATTRIBUTE_REPARSE_POINT, IO_REPARSE_TAG_SYMLINK)
                .is_name_surrogate()
        );
        assert_eq!(
            classify_reparse_tag(
                FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT,
                IO_REPARSE_TAG_MOUNT_POINT
            ),
            ReparseKind::MountPoint
        );
        assert!(
            classify_reparse_tag(FILE_ATTRIBUTE_REPARSE_POINT, IO_REPARSE_TAG_MOUNT_POINT)
                .is_name_surrogate()
        );

        // Unknown tags with bit 29 set -> UnknownSurrogate (never traversed!).
        for tag in [
            REPARSE_TAG_NAME_SURROGATE_BIT,
            0x2000_0001,
            0x2000_9999,
            0xA000_001D, // IO_REPARSE_TAG_LX_SYMLINK (WSL symlink)
            0xA000_001F,
        ] {
            assert_eq!(
                classify_reparse_tag(FILE_ATTRIBUTE_REPARSE_POINT, tag),
                ReparseKind::UnknownSurrogate(tag)
            );
            assert!(classify_reparse_tag(FILE_ATTRIBUTE_REPARSE_POINT, tag).is_name_surrogate());
        }

        // Known non-surrogate storage tags (bit 29 == 0) -> ordinary files/folders.
        for tag in [
            0x8000_0013, // IO_REPARSE_TAG_DEDUP
            0x8000_0017, // IO_REPARSE_TAG_WOF
            0x9000_001A, // IO_REPARSE_TAG_CLOUD
            0x9000_101A, // IO_REPARSE_TAG_CLOUD_1
            0x8000_001B, // IO_REPARSE_TAG_APPEXECLINK
            0x0000_0000,
        ] {
            assert_eq!(
                classify_reparse_tag(FILE_ATTRIBUTE_REPARSE_POINT, tag),
                ReparseKind::NonSurrogate(tag)
            );
            assert!(!classify_reparse_tag(FILE_ATTRIBUTE_REPARSE_POINT, tag).is_name_surrogate());
        }
    }

    #[test]
    fn validate_single_child_name_rejects_traversal_and_separators() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        for bad in ["", ".", "..", r"a\b", "a/b", r"\x", "x\0y"] {
            assert!(validate_single_child_name(&w(bad)).is_err(), "{bad:?}");
        }
        for good in ["file.txt", "보고서.xlsx", "trailing.", "a..b", ".hidden"] {
            assert!(validate_single_child_name(&w(good)).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn relative_open_create_rename_streams_and_delete_return_counters_to_baseline() {
        let _guard = crate::tests::COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = crate::LiveCounters::snapshot();

        let dir = make_temp_dir("rel");
        {
            let dir_h = open_root_no_follow(
                &ext_wide(&dir),
                OpenAccess::DirCreateWrite,
                ShareMode::ReadWrite,
                false,
            )
            .unwrap();
            let tmp_name: Vec<u16> = ".quad-explorer-1-1.tmp".encode_utf16().collect();
            let dst_name: Vec<u16> = "final.txt".encode_utf16().collect();
            let ads_name: Vec<u16> = ":note:$DATA".encode_utf16().collect();

            let tmp_h = create_relative_file_exclusive(
                &dir_h,
                &tmp_name,
                OpenAccess::FileReadWriteDelete,
                ShareMode::ReadWrite,
                false,
            )
            .unwrap();
            assert_eq!(write_handle(&tmp_h, b"hello world").unwrap(), 11);

            let ads_h = create_relative_stream_exclusive(
                &tmp_h,
                &ads_name,
                OpenAccess::StreamWrite,
                ShareMode::All,
            )
            .unwrap();
            assert_eq!(write_handle(&ads_h, b"stream-data").unwrap(), 11);
            drop(ads_h);

            let streams = enumerate_streams(&tmp_h).unwrap();
            assert!(streams.iter().any(|s| s.size == 11));
            assert!(
                streams.iter().any(|s| String::from_utf16_lossy(&s.name)
                    .eq_ignore_ascii_case(":note:$DATA")
                    && s.size == 11),
                "{streams:?}"
            );

            rename_by_handle_relative(&tmp_h, &dir_h, &dst_name, false, false).unwrap();
            drop(tmp_h);

            assert!(!dir.join(".quad-explorer-1-1.tmp").exists());
            assert_eq!(
                std::fs::read(dir.join("final.txt")).unwrap(),
                b"hello world"
            );

            // Open main + ADS together (cross-volume move source pattern).
            let mv_h = open_relative_existing(
                &dir_h,
                &dst_name,
                OpenAccess::FileMoveSource,
                ShareMode::ReadOnly,
                false,
            )
            .unwrap();
            let mv_ads = open_relative_stream_existing(
                &mv_h,
                &ads_name,
                OpenAccess::StreamRead,
                ShareMode::ReadDelete,
            )
            .unwrap();
            let mut ads_buf = [0u8; 32];
            assert_eq!(read_handle(&mv_ads, &mut ads_buf).unwrap(), 11);
            assert_eq!(&ads_buf[..11], b"stream-data");
            // External write to main stream must fail (sharing violation).
            assert!(
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(dir.join("final.txt"))
                    .is_err()
            );
            // External write to named stream must fail (sharing violation).
            let ads_ext = WideCString::new(&format!(
                r"\\?\{}:note:$DATA",
                dir.join("final.txt").display()
            ))
            .unwrap();
            assert!(
                open_root_no_follow(&ads_ext, OpenAccess::StreamWrite, ShareMode::All, false)
                    .is_err()
            );
            // External DELETE on main file must fail (sharing violation).
            assert!(
                open_relative_existing(
                    &dir_h,
                    &dst_name,
                    OpenAccess::FileDeleteOnly,
                    ShareMode::All,
                    false
                )
                .is_err()
            );
            drop(mv_ads);
            delete_by_handle_posix(&mv_h).unwrap();
            drop(mv_h);
            assert!(!dir.join("final.txt").exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(crate::LiveCounters::snapshot(), before);
    }

    #[test]
    fn unbuffered_write_and_exact_eof_handles_non_sector_aligned_size() {
        let _guard = crate::tests::COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = crate::LiveCounters::snapshot();
        let dir = make_temp_dir("unbuf");
        {
            let dir_h = open_root_no_follow(
                &ext_wide(&dir),
                OpenAccess::DirCreateWrite,
                ShareMode::ReadWrite,
                false,
            )
            .unwrap();
            let name: Vec<u16> = "big.bin".encode_utf16().collect();
            let sector = query_sector_size(&dir_h) as usize;
            let payload_len = sector * 3 + 123;
            let payload: Vec<u8> = (0..payload_len).map(|i| (i * 31 % 251) as u8).collect();

            let h = create_relative_file_exclusive(
                &dir_h,
                &name,
                OpenAccess::FileReadWriteDelete,
                ShareMode::None,
                true,
            )
            .unwrap();
            let padded_len = payload_len.div_ceil(sector) * sector;
            let mut abuf = AlignedBuffer::new(padded_len, sector).unwrap();
            abuf.as_mut_slice()[..payload_len].copy_from_slice(&payload);
            assert_eq!(
                write_handle(&h, &abuf.as_slice()[..padded_len]).unwrap(),
                padded_len
            );
            set_end_of_file(&h, payload_len as u64).unwrap();
            assert_eq!(query_file_size(&h).unwrap(), payload_len as u64);
            drop(h);

            assert_eq!(std::fs::read(dir.join("big.bin")).unwrap(), payload);
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(crate::LiveCounters::snapshot(), before);
    }
}

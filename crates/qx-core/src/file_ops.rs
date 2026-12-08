//! Safe off-UI-thread file operations engine (docs/architecture.md §3).
//!
//! Safety invariants enforced here (with `#![deny(unsafe_code)]`):
//! - Name-surrogate reparse points (any tag with bit 29 set) are NEVER traversed.
//! - Every child below the operation root is opened strictly relative to its verified, held parent
//!   handle (opened without `FILE_SHARE_DELETE`), checking attributes, reparse tag, and File ID.
//! - EFS-encrypted files (`FILE_ATTRIBUTE_ENCRYPTED`) are skipped and reported BEFORE creating any
//!   destination file or temp file.
//! - Destinations are NEVER written in place (protecting external hard links): every file writes
//!   into an exclusive `.quad-explorer-<op>-<n>.tmp` file and atomically replaces only the target
//!   directory entry via `FileRenameInformationEx`.
//! - Cross-volume moves delete the source ONLY after verifying every copied stream at the
//!   destination and confirming the final source stream set matches the **manifest actually
//!   written**; anything that cannot be guaranteed keeps both copies and reports a partial move.
//! - Recycle Bin pre-checks volumes, never silently turns into permanent delete, and accounts for
//!   recycled (restorable), permanently deleted, skipped, failed, and not-reached items separately.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use qx_win::file_ops::{
    AlignedBuffer, AttributeTagInfo, BasicFileInfo, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT, FileIdentity, OpenAccess, ReparseKind,
    Sha256, ShareMode, StreamInfo, VolumeStreamSupport, create_relative_dir_exclusive,
    create_relative_file_exclusive, create_relative_stream_exclusive, delete_by_handle_posix,
    enumerate_streams, flush_handle, get_reparse_point_raw, list_dir_children_with_ids,
    open_existing_dir_follow, open_relative_existing, open_relative_stream_existing,
    parse_symlink_reparse_data, query_attribute_tag, query_basic_info, query_file_identity,
    query_file_size, query_sector_size, query_volume_stream_support, read_handle,
    rename_by_handle_relative, same_volume, seek_handle, set_basic_info,
    set_delete_pending_classic, set_end_of_file, set_reparse_point_raw, validate_single_child_name,
    write_handle,
};
use qx_win::fs::final_path_of;
use qx_win::shell_ops::{
    PinnedRecycleItem, ReplacedRecycleItem, ShellRecycleResult, can_volume_recycle,
    exceeds_recycle_capacity, recycle_bin_delete_items,
};
use qx_win::text::equals_ignore_case;
use qx_win::{ComInit, WideCString, WinError, WinHandle};

use crate::Error;
use crate::path::{WidePath, final_path_is_local};

/// Default threshold above which copy/move switches to unbuffered I/O (256 MiB per §3).
pub const DEFAULT_UNBUFFERED_THRESHOLD: u64 = 256 * 1024 * 1024;
/// Standard buffered copy chunk size (256 KiB).
const BUFFERED_CHUNK_SIZE: usize = 256 * 1024;
/// Unbuffered copy chunk size (1 MiB, multiple of all NTFS/disk sector sizes).
const UNBUFFERED_CHUNK_SIZE: usize = 1024 * 1024;
/// Minimum interval between progress notifications posted to the UI thread.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(50);

/// Win32 error codes checked explicitly by the engine.
const ERROR_INVALID_FUNCTION: u32 = 1;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_SHARING_VIOLATION: u32 = 32;
const ERROR_LOCK_VIOLATION: u32 = 33;
const ERROR_NOT_SUPPORTED: u32 = 50;
const ERROR_FILE_EXISTS: u32 = 80;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_DIR_NOT_EMPTY: u32 = 145;
const ERROR_ALREADY_EXISTS: u32 = 183;
const ERROR_PRIVILEGE_NOT_HELD: u32 = 1314;

/// Attribute mask safe to copy onto newly created destination files.
const COPYABLE_FILE_ATTRS: u32 = 0x0001 | 0x0002 | 0x0004 | 0x0020; // READONLY | HIDDEN | SYSTEM | ARCHIVE

static NEXT_OP_ID: AtomicU64 = AtomicU64::new(1);

pub fn alloc_op_id() -> u64 {
    NEXT_OP_ID.fetch_add(1, Ordering::Relaxed)
}

/// High-level kind of file operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Copy,
    Move,
    PermanentDelete,
    RecycleBinDelete,
    Rename,
    NewFolder,
}

impl OpKind {
    pub fn verb_present(self) -> &'static str {
        match self {
            Self::Copy => "Copying",
            Self::Move => "Moving",
            Self::PermanentDelete => "Deleting permanently",
            Self::RecycleBinDelete => "Moving to Recycle Bin",
            Self::Rename => "Renaming",
            Self::NewFolder => "Creating folder",
        }
    }

    pub fn verb_past(self) -> &'static str {
        match self {
            Self::Copy => "Copied",
            Self::Move => "Moved",
            Self::PermanentDelete => "Deleted permanently",
            Self::RecycleBinDelete => "Recycle Bin delete",
            Self::Rename => "Renamed",
            Self::NewFolder => "Created folder",
        }
    }
}

/// User choice in the name-conflict dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictChoice {
    Overwrite,
    Skip,
    Rename,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConflictDecision {
    pub choice: ConflictChoice,
    pub apply_to_all: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadOnlyDecision {
    pub clear_readonly: bool,
    pub apply_to_all: bool,
    pub cancel: bool,
}

/// User choice when some items cannot go to the Recycle Bin (§3.2). Skip is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NonRecyclableDecision {
    #[default]
    SkipAll,
    DeletePermanently,
    Cancel,
}

/// Prompt sent from the file-operation worker to the UI thread (or test callback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOpPrompt {
    Conflict {
        src_name: Vec<u16>,
        dst_path_display: Vec<u16>,
        src_is_dir: bool,
        dst_is_dir: bool,
    },
    ReadOnly {
        item_display: Vec<u16>,
        is_delete: bool,
    },
    NonRecyclable {
        items: Vec<Vec<u16>>,
    },
}

/// Answer returned from the UI thread (or test callback) to the waiting worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptReply {
    Conflict(ConflictDecision),
    ReadOnly(ReadOnlyDecision),
    NonRecyclable(NonRecyclableDecision),
}

/// Periodic progress update emitted while an operation runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressUpdate {
    pub op_id: u64,
    pub kind: OpKind,
    pub current_item: Vec<u16>,
    pub items_done: u64,
    pub items_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub queued_ops: usize,
}

/// Reason an item was skipped without completing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    UserSkipped,
    EncryptedEfs,
    UnknownNameSurrogate(u32),
    SymlinkPrivilegeDenied,
    ParentSwappedOrIdChanged,
    IdentityUnavailable,
    SameFile,
    CannotMoveIntoSelf,
    SourceBusy,
    ReadOnlyDeclined,
    TargetIsDirectory,
    NotRecyclable,
    ReplaceNotSupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedItem {
    pub path: String,
    pub reason: SkipReason,
}

/// Reason a cross-volume move kept both source and destination copy (§3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartialMoveReason {
    SizeChanged,
    ChangeTimeChanged,
    ChangeTimeUnavailable,
    StreamSetChanged,
    StreamListUnavailable,
    StreamCollision,
    LastWriteTimeChanged,
    DestinationChanged,
    ClearDeleteMarkFailed(u32),
    SourceDeleteFailed(u32),
    NonEmptySourceDir,
    ReadOnlyDeclined,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialMoveItem {
    pub src: String,
    pub dst: String,
    pub reason: PartialMoveReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedItem {
    pub path: String,
    pub op: &'static str,
    pub code: u32,
}

/// Verified parent + item identity snapshot captured before confirmation or queueing so execution
/// never acts on a different item if a parent link was retargeted or the item was replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedIdentity {
    pub parent_id: (u64, [u8; 16]),
    pub item_id: (u64, [u8; 16]),
    pub is_dir: bool,
    pub is_name_surrogate: bool,
}

impl VerifiedIdentity {
    #[inline]
    pub fn from_handles(
        parent_id: FileIdentity,
        item_id: FileIdentity,
        item_tag: AttributeTagInfo,
    ) -> Self {
        Self {
            parent_id: (parent_id.volume_serial, parent_id.file_id),
            item_id: (item_id.volume_serial, item_id.file_id),
            is_dir: item_tag.is_dir(),
            is_name_surrogate: item_tag.reparse_kind().is_name_surrogate(),
        }
    }
}

/// Captures the verified `(parent_id, item_id, kind)` of `(parent, leaf_name)` without following
/// any name-surrogate leaf. Returns `None` if either handle cannot be opened or queried.
pub fn snapshot_item_identity(parent: &WidePath, leaf_name: &[u16]) -> Option<VerifiedIdentity> {
    let parent_cstr = parent.extended_cstr().ok()?;
    let parent_h =
        open_existing_dir_follow(&parent_cstr, OpenAccess::DirHold, ShareMode::All).ok()?;
    let parent_id = query_file_identity(&parent_h).ok()?;
    let item_h = open_relative_existing(
        &parent_h,
        leaf_name,
        OpenAccess::ReparseRead,
        ShareMode::All,
        false,
    )
    .ok()?;
    let item_id = query_file_identity(&item_h).ok()?;
    let item_tag = query_attribute_tag(&item_h).ok()?;
    Some(VerifiedIdentity::from_handles(parent_id, item_id, item_tag))
}

/// Captures verified identities for `names` inside `verified_parent` by opening `verified_parent`
/// once (always invoked on a background I/O worker, never on the UI thread).
///
/// Checks `cancel` between items; returns `None` for any item whose File ID or metadata cannot be
/// queried (callers with `require_identities = true` treat `None` as unverifiable and skip, never
/// as an unchecked match).
pub fn snapshot_items_identities(
    verified_parent: &WidePath,
    names: &[Vec<u16>],
) -> Vec<Option<VerifiedIdentity>> {
    snapshot_items_identities_cancellable(verified_parent, names, &AtomicBool::new(false))
}

/// Cancellable variant of `snapshot_items_identities` used by `IoPool` workers.
pub fn snapshot_items_identities_cancellable(
    verified_parent: &WidePath,
    names: &[Vec<u16>],
    cancel: &AtomicBool,
) -> Vec<Option<VerifiedIdentity>> {
    if names.is_empty() || cancel.load(Ordering::Acquire) {
        return vec![None; names.len()];
    }
    let Ok(parent_cstr) = verified_parent.extended_cstr() else {
        return vec![None; names.len()];
    };
    let Ok(parent_h) = open_existing_dir_follow(&parent_cstr, OpenAccess::DirHold, ShareMode::All)
    else {
        return vec![None; names.len()];
    };
    if cancel.load(Ordering::Acquire) {
        return vec![None; names.len()];
    }
    let Ok(parent_id) = query_file_identity(&parent_h) else {
        return vec![None; names.len()];
    };
    if parent_id.file_id == [0u8; 16] {
        return vec![None; names.len()];
    }
    names
        .iter()
        .map(|leaf_name| {
            if cancel.load(Ordering::Acquire) {
                return None;
            }
            let Ok(item_h) = open_relative_existing(
                &parent_h,
                leaf_name,
                OpenAccess::ReparseRead,
                ShareMode::All,
                false,
            ) else {
                return None;
            };
            let Ok(item_id) = query_file_identity(&item_h) else {
                return None;
            };
            if item_id.file_id == [0u8; 16] {
                return None;
            }
            let Ok(item_tag) = query_attribute_tag(&item_h) else {
                return None;
            };
            Some(VerifiedIdentity::from_handles(parent_id, item_id, item_tag))
        })
        .collect()
}

/// Resolves the expected identity for item `idx` from `options`.
///
/// When `options.require_identities` is true OR `options.expected_identities` is non-empty, a
/// missing (`None`) entry is NEVER treated as an unchecked pass — it returns
/// `Err(SkipReason::IdentityUnavailable)` so the item is safely skipped.
fn resolve_expected_identity(
    options: &FileOpOptions,
    idx: usize,
) -> Result<Option<VerifiedIdentity>, SkipReason> {
    if options.require_identities || !options.expected_identities.is_empty() {
        match options.expected_identities.get(idx).and_then(|v| *v) {
            Some(id) => Ok(Some(id)),
            None => Err(SkipReason::IdentityUnavailable),
        }
    } else {
        Ok(None)
    }
}

/// One stream verified by name (case-folded), byte length, and SHA-256 content hash.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct VerifiedStreamHash {
    pub name_lower: Vec<u16>,
    pub size: u64,
    pub sha256: [u8; 32],
}

impl VerifiedStreamHash {
    pub fn new(name: &[u16], size: u64, sha256: [u8; 32]) -> Self {
        Self {
            name_lower: ascii_lower_utf16(name),
            size,
            sha256,
        }
    }
}

/// Verified stream-set expectation stored in `CreatedDestRecord`.
///
/// There is intentionally no "skip check" variant: if a stream-capable or unknown volume fails
/// stream enumeration/hashing at creation time, no `CreatedDestRecord` is emitted at all so
/// cleanup always leaves unverifiable items in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpectedStreams {
    /// Volume explicitly reported no `FILE_NAMED_STREAMS` support (e.g. FAT/exFAT).
    UnsupportedVolume,
    /// Exact sorted set of non-default named streams (with SHA-256 hashes) verified at creation.
    Verified(Vec<VerifiedStreamHash>),
}

/// Record of a destination item newly created by this operation (for safe post-cancel cleanup).
///
/// Carries the exact verified parent/item File IDs, timestamps, and per-stream SHA-256 content
/// hashes so cleanup refuses to delete any item whose parent link was swapped, whose File ID
/// changed, or whose content/streams (including same-length edits) were modified after creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedDestRecord {
    pub parent: WidePath,
    pub parent_identity: (u64, [u8; 16]),
    pub leaf_name: Vec<u16>,
    pub item_identity: (u64, [u8; 16]),
    pub is_dir: bool,
    pub expected_size: u64,
    pub expected_change_time: i64,
    pub expected_last_write_time: i64,
    /// SHA-256 of the main `::$DATA` stream for files (`None` for directories).
    pub expected_main_sha256: Option<[u8; 32]>,
    pub expected_streams: ExpectedStreams,
    pub expected_was_readonly: bool,
}

/// Exact accounting of a Recycle Bin batch per docs/architecture.md §3.2.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecycleAccounting {
    /// Items where `PostDeleteItem` succeeded with `psiNewlyCreated != NULL` (restorable).
    pub recycled: u64,
    /// Items deleted permanently (shell nuked with `psiNewlyCreated == NULL`, or user-approved
    /// permanent delete from the pre-check dialog). NOT restorable.
    pub deleted_permanently: u64,
    /// Items skipped in our pre-check dialog.
    pub skipped: u64,
    /// Items that failed with an HRESULT / Win32 error.
    pub failed: u64,
    /// Items queued to the shell that never received a `PostDeleteItem` callback.
    pub not_reached: u64,
    /// True if the shell reported `GetAnyOperationsAborted` or user cancelled.
    pub aborted: bool,
    /// Captured `$Recycle.Bin` paths of recycled items (non-NULL `psiNewlyCreated`).
    pub recycled_paths: Vec<Vec<u16>>,
    /// Items replaced after the shell's last check: what the shell took is not what was selected.
    pub replaced: Vec<ReplacedRecycleItem>,
    /// Items whose outcome could not be known (neither recycled nor deleted is claimed).
    pub uncertain: Vec<Vec<u16>>,
    /// Temporary second names that could not be removed while the file is confirmed elsewhere
    /// (same file ID): spare names the user may delete.
    pub guards_left: Vec<Vec<u16>>,
    /// Temporary second names that could not be renamed back: each may be the file's only name.
    pub guards_only_copy: Vec<Vec<u16>>,
    /// Temporary names whose content could not be verified.
    pub unverified_names: Vec<Vec<u16>>,
}

impl RecycleAccounting {
    /// Formats each group separately, calling ONLY recycled items restorable (§3.2).
    pub fn format_summary(&self) -> String {
        let mut parts = Vec::new();
        if self.aborted {
            parts.push("Cancelled.".to_string());
        }
        parts.push(format!("Recycle Bin: {} (can be restored).", self.recycled));
        if self.deleted_permanently > 0 {
            parts.push(format!(
                "Deleted permanently: {}.",
                self.deleted_permanently
            ));
        }
        if self.skipped > 0 {
            parts.push(format!("Skipped: {}.", self.skipped));
        }
        if self.failed > 0 {
            parts.push(format!("Failed: {}.", self.failed));
        }
        if self.not_reached > 0 {
            parts.push(format!("Not touched: {}.", self.not_reached));
        }
        let join = |paths: &[Vec<u16>]| {
            paths
                .iter()
                .map(|p| String::from_utf16_lossy(p))
                .collect::<Vec<_>>()
                .join(", ")
        };
        if !self.uncertain.is_empty() {
            parts.push(format!(
                "Outcome unknown: {} ({}).",
                self.uncertain.len(),
                join(&self.uncertain)
            ));
        }
        if !self.guards_left.is_empty() {
            parts.push(format!(
                "Temporary second name(s) of the selected file(s) could not be removed: {}. Each is the same file; delete it yourself if you no longer need it.",
                join(&self.guards_left)
            ));
        }
        if !self.guards_only_copy.is_empty() {
            parts.push(format!(
                "The selected file(s) could not be put back under their own name(s) and are now at: {}. This is your file; keep it.",
                join(&self.guards_only_copy)
            ));
        }
        if !self.unverified_names.is_empty() {
            parts.push(format!(
                "Temporary name(s) could not be checked: {}. What is there now is unverified.",
                join(&self.unverified_names)
            ));
        }
        for r in &self.replaced {
            let what = match r.recycled_as {
                Some(ref bin) => format!(
                    "the Recycle Bin holds the replacement ({}), restore it from there",
                    String::from_utf16_lossy(bin)
                ),
                None => "the replacement was deleted permanently".to_string(),
            };
            let original = match r.original_now_at {
                Some(ref p) => format!(
                    "the item you selected is now at {}",
                    String::from_utf16_lossy(p)
                ),
                None => "where the item you selected went is unknown".to_string(),
            };
            parts.push(format!(
                "{} was replaced before the shell deleted it: {what}; {original}.",
                String::from_utf16_lossy(&r.path)
            ));
        }
        parts.join(" ")
    }
}

/// Classifies raw shell Recycle Bin callbacks plus pre-check outcomes into exact counts (§3.2).
pub fn classify_recycle_results(
    shell_batch_count: usize,
    precheck_skipped: u64,
    precheck_perm_ok: u64,
    precheck_perm_failed: u64,
    shell_res: &ShellRecycleResult,
) -> RecycleAccounting {
    let mut acc = RecycleAccounting {
        skipped: precheck_skipped
            + shell_res.identity_mismatches.len() as u64
            + shell_res.refused_not_recyclable.len() as u64,
        replaced: shell_res.replaced_after_check.clone(),
        uncertain: shell_res.uncertain.clone(),
        guards_left: shell_res.guards_left.clone(),
        guards_only_copy: shell_res.guards_only_copy.clone(),
        unverified_names: shell_res.unverified_names.clone(),
        deleted_permanently: precheck_perm_ok,
        failed: precheck_perm_failed + shell_res.parse_failures.len() as u64,
        aborted: shell_res.aborted,
        ..Default::default()
    };

    for ev in &shell_res.events {
        if ev.hr >= 0 {
            if ev.newly_created_present {
                acc.recycled += 1;
                if let Some(ref p) = ev.newly_created_path {
                    acc.recycled_paths.push(p.clone());
                }
            } else {
                // Succeeded with NULL `psiNewlyCreated`: shell nuked it permanently!
                acc.deleted_permanently += 1;
            }
        } else {
            acc.failed += 1;
        }
    }

    let accounted = shell_res.events.len()
        + shell_res.parse_failures.len()
        + shell_res.identity_mismatches.len()
        + shell_res.refused_not_recyclable.len()
        + shell_res.uncertain.len();
    acc.not_reached = shell_batch_count.saturating_sub(accounted) as u64;
    acc
}

/// Complete report returned when any file operation finishes or cancels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOpReport {
    pub op_id: u64,
    pub kind: OpKind,
    pub cancelled: bool,
    pub succeeded: u64,
    pub items_total: u64,
    pub skipped: Vec<SkippedItem>,
    pub partial_moves: Vec<PartialMoveItem>,
    pub failed: Vec<FailedItem>,
    pub recycle: Option<RecycleAccounting>,
    /// Newly created destination copies whose corresponding source was NOT deleted (only populated
    /// for cross-volume moves that were cancelled or partially moved).
    pub unmoved_created_copies: Vec<CreatedDestRecord>,
    /// User-facing destination path label (when applicable).
    pub dst_display: Option<String>,
}

impl FileOpReport {
    fn new(op_id: u64, kind: OpKind, dst_display: Option<String>) -> Self {
        Self {
            op_id,
            kind,
            cancelled: false,
            succeeded: 0,
            items_total: 0,
            skipped: Vec::new(),
            partial_moves: Vec::new(),
            failed: Vec::new(),
            recycle: None,
            unmoved_created_copies: Vec::new(),
            dst_display,
        }
    }

    pub fn has_issues(&self) -> bool {
        if self.cancelled
            || !self.skipped.is_empty()
            || !self.partial_moves.is_empty()
            || !self.failed.is_empty()
        {
            return true;
        }
        if let Some(ref r) = self.recycle {
            return r.aborted
                || r.deleted_permanently > 0
                || r.skipped > 0
                || r.failed > 0
                || r.not_reached > 0;
        }
        false
    }

    pub fn format_summary(&self) -> String {
        if let Some(ref r) = self.recycle {
            return r.format_summary();
        }
        let mut parts = Vec::new();
        if self.cancelled {
            if self.kind == OpKind::Move && self.items_total > 0 {
                let remaining = self.items_total.saturating_sub(self.succeeded);
                let dst_part = self
                    .dst_display
                    .as_deref()
                    .map(|d| format!(" to {d}"))
                    .unwrap_or_default();
                parts.push(format!(
                    "Cancelled: {} of {} items moved{dst_part}, {remaining} still at the source.",
                    self.succeeded, self.items_total
                ));
            } else {
                parts.push(format!(
                    "Cancelled: {} {} so far.",
                    self.succeeded,
                    self.kind.verb_past().to_lowercase()
                ));
            }
        } else {
            parts.push(format!(
                "{} {} item(s).",
                self.kind.verb_past(),
                self.succeeded
            ));
        }
        if !self.partial_moves.is_empty() {
            parts.push(format!(
                "Partial move (source kept, copy kept): {}.",
                self.partial_moves.len()
            ));
        }
        if !self.skipped.is_empty() {
            let efs = self
                .skipped
                .iter()
                .filter(|s| s.reason == SkipReason::EncryptedEfs)
                .count();
            if efs > 0 {
                parts.push(format!(
                    "Skipped: {} ({efs} encrypted EFS).",
                    self.skipped.len()
                ));
            } else {
                parts.push(format!("Skipped: {}.", self.skipped.len()));
            }
        }
        if !self.failed.is_empty() {
            parts.push(format!("Failed: {}.", self.failed.len()));
        }
        parts.join(" ")
    }
}

// =================================================================================================
// Step 4 pure decision logic for cross-volume move (docs/architecture.md §3)
// =================================================================================================

/// Normalized stream entry `(lowercase_name, size)` for manifest comparison.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct StreamManifestEntry {
    pub name_lower: Vec<u16>,
    pub size: u64,
}

impl StreamManifestEntry {
    pub fn new(name: &[u16], size: u64) -> Self {
        Self {
            name_lower: ascii_lower_utf16(name),
            size,
        }
    }
}

/// Manifest of every stream ACTUALLY written and verified at the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenStreamManifest {
    pub main_size: u64,
    pub streams: Vec<StreamManifestEntry>,
}

impl WrittenStreamManifest {
    pub fn new(main_size: u64, mut streams: Vec<StreamManifestEntry>) -> Self {
        streams.sort();
        Self { main_size, streams }
    }
}

/// Source file metadata captured before copying.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceSnapshotBefore {
    pub main_size: u64,
    pub change_time: i64,
    pub last_write_time: i64,
    pub volume_streams: VolumeStreamSupport,
}

/// Source file metadata re-read right before requesting source deletion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSnapshotAfter {
    pub main_size: u64,
    pub change_time: i64,
    pub last_write_time: i64,
    /// `None` if `FileStreamInfo` could not be read.
    pub streams: Option<Vec<StreamManifestEntry>>,
}

/// Step 4 decision: delete the source, or keep both source and destination copy as a partial move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step4Decision {
    DeleteSource,
    KeepSource(PartialMoveReason),
}

/// Pure step 4 decision for cross-volume moves (§3):
///
/// Compares the final source stream names and sizes against the **manifest actually written to the
/// destination** (not merely the initial listing), along with `ChangeTime` and main stream size.
/// Anything that cannot guarantee the full stream set stays at the source (`KeepSource`).
pub fn decide_source_delete(
    before: &SourceSnapshotBefore,
    written: &WrittenStreamManifest,
    after: &SourceSnapshotAfter,
) -> Step4Decision {
    if after.main_size != written.main_size || after.main_size != before.main_size {
        return Step4Decision::KeepSource(PartialMoveReason::SizeChanged);
    }

    match before.volume_streams {
        VolumeStreamSupport::Supported => {
            if before.change_time == 0 || after.change_time == 0 {
                return Step4Decision::KeepSource(PartialMoveReason::ChangeTimeUnavailable);
            }
            if after.change_time != before.change_time {
                return Step4Decision::KeepSource(PartialMoveReason::ChangeTimeChanged);
            }
            let Some(ref raw_streams) = after.streams else {
                return Step4Decision::KeepSource(PartialMoveReason::StreamListUnavailable);
            };
            let mut normalized = raw_streams.clone();
            normalized.sort();
            if normalized != written.streams {
                return Step4Decision::KeepSource(PartialMoveReason::StreamSetChanged);
            }
            Step4Decision::DeleteSource
        }
        VolumeStreamSupport::Unsupported => {
            // Volumes without named streams (FAT/exFAT): compare main stream size and
            // last-write time; reject if timestamps are missing/changed or named streams appear.
            if !written
                .streams
                .iter()
                .all(|s| is_default_data_stream(&s.name_lower))
            {
                return Step4Decision::KeepSource(PartialMoveReason::StreamSetChanged);
            }
            if let Some(ref s) = after.streams
                && !s.iter().all(|e| is_default_data_stream(&e.name_lower))
            {
                return Step4Decision::KeepSource(PartialMoveReason::StreamSetChanged);
            }
            if before.last_write_time == 0
                || after.last_write_time == 0
                || after.last_write_time != before.last_write_time
            {
                return Step4Decision::KeepSource(PartialMoveReason::LastWriteTimeChanged);
            }
            Step4Decision::DeleteSource
        }
        VolumeStreamSupport::Unknown => {
            // Cannot prove whether the volume supports named streams -> keep source safely!
            Step4Decision::KeepSource(PartialMoveReason::StreamListUnavailable)
        }
    }
}

fn ascii_lower_utf16(s: &[u16]) -> Vec<u16> {
    s.iter()
        .map(|&c| {
            if (u16::from(b'A')..=u16::from(b'Z')).contains(&c) {
                c + 32
            } else {
                c
            }
        })
        .collect()
}

/// True iff `stream_name` is the default main data stream `::$DATA` (case-insensitive).
pub fn is_default_data_stream(stream_name: &[u16]) -> bool {
    const DEFAULT_DATA: [u16; 7] = [
        b':' as u16,
        b':' as u16,
        b'$' as u16,
        b'd' as u16,
        b'a' as u16,
        b't' as u16,
        b'a' as u16,
    ];
    stream_name.len() == DEFAULT_DATA.len()
        && stream_name.iter().zip(DEFAULT_DATA.iter()).all(|(&a, &b)| {
            let la = if (u16::from(b'A')..=u16::from(b'Z')).contains(&a) {
                a + 32
            } else {
                a
            };
            la == b
        })
}

/// Validates a user-entered file or folder name (for Rename / New Folder).
pub fn validate_user_entry_name(name: &[u16]) -> Result<(), Error> {
    validate_single_child_name(name)
        .map_err(|e| Error::io("validate_name", String::from_utf16_lossy(name), e.code()))?;
    const BAD_CHARS: [u16; 9] = [
        b'\\' as u16,
        b'/' as u16,
        b':' as u16,
        b'*' as u16,
        b'?' as u16,
        b'"' as u16,
        b'<' as u16,
        b'>' as u16,
        b'|' as u16,
    ];
    if name.iter().any(|c| *c < 0x20 || BAD_CHARS.contains(c)) {
        return Err(Error::io(
            "validate_name",
            String::from_utf16_lossy(name),
            123, // ERROR_INVALID_NAME
        ));
    }
    Ok(())
}

/// Generates a non-colliding candidate name `stem (n).ext` (or `name (n)` for folders/no-ext).
pub fn numbered_rename_candidate(original: &[u16], is_dir: bool, n: u32) -> Vec<u16> {
    let suffix: Vec<u16> = format!(" ({n})").encode_utf16().collect();
    if is_dir {
        let mut out = Vec::with_capacity(original.len() + suffix.len());
        out.extend_from_slice(original);
        out.extend_from_slice(&suffix);
        return out;
    }
    // Split on the last `.` if not leading (e.g. `.gitignore` keeps whole name as stem).
    if let Some(dot) = original.iter().rposition(|&c| c == b'.' as u16)
        && dot > 0
    {
        let mut out = Vec::with_capacity(original.len() + suffix.len());
        out.extend_from_slice(&original[..dot]);
        out.extend_from_slice(&suffix);
        out.extend_from_slice(&original[dot..]);
        return out;
    }
    let mut out = Vec::with_capacity(original.len() + suffix.len());
    out.extend_from_slice(original);
    out.extend_from_slice(&suffix);
    out
}

// =================================================================================================
// Options, test hooks, and execution context
// =================================================================================================

#[cfg(any(test, feature = "test-hooks"))]
pub type PathHook = Arc<dyn Fn(&[u16]) + Send + Sync>;
#[cfg(any(test, feature = "test-hooks"))]
pub type CanRecycleHook = Arc<dyn Fn(&WidePath) -> bool + Send + Sync>;
#[cfg(any(test, feature = "test-hooks"))]
pub type ErrorInjectHook = Arc<dyn Fn(&[u16]) -> Option<u32> + Send + Sync>;

/// Test hooks for adversarial §3 acceptance tests (strictly absent from release binaries!).
#[cfg(any(test, feature = "test-hooks"))]
#[derive(Clone, Default)]
pub struct FileOpTestHooks {
    /// Fires in permanent delete immediately after opening & verifying a directory handle.
    pub after_dir_verified: Option<PathHook>,
    /// Fires after listing a parent directory and immediately before relative-opening a child.
    pub before_child_open: Option<PathHook>,
    /// Fires during copying a file's main stream (after the first chunk is read).
    pub during_copy_stream: Option<PathHook>,
    /// Fires after step 3 destination verification and before `FileRenameInformationEx`.
    pub after_verify_before_rename: Option<PathHook>,
    /// Fires after destination is verified & renamed into place, right before step 4 check/delete.
    pub after_verify_before_delete: Option<PathHook>,
    /// Fires after step 4 confirmation #1 (and any read-only approval) and BEFORE the final
    /// pre-mark stream/ChangeTime confirmation check.
    pub after_first_check_before_final_check: Option<PathHook>,
    /// Fires immediately after the final pre-mark stream check and right BEFORE
    /// `set_delete_pending_classic(true)` locks the source handle.
    pub after_final_precheck_before_delete_mark: Option<PathHook>,
    /// Fires immediately after `set_delete_pending_classic(true)` and BEFORE post-mark
    /// re-enumeration through the held source handle.
    pub after_delete_mark_before_recheck: Option<PathHook>,
    /// Fires immediately after `delete_by_handle_posix` succeeded on the confirmed source handle.
    pub after_delete_request: Option<PathHook>,
    /// Fires inside `transfer_directory_tree` after copying children and before final dir checks.
    pub before_dir_move_delete: Option<PathHook>,
    /// Fires inside `recycle_bin_delete` after pre-check / dialog and right before final re-verify.
    pub before_shell_recycle: Option<PathHook>,
    /// Fires inside `recycle_bin_delete` right after verifying & pinning each item handle and
    /// immediately before Windows Shell parses the path into a PIDL / `IShellItem`.
    pub after_recycle_verify_before_shell_parse: Option<PathHook>,
    /// Injects a Win32 error code when flushing a destination file/stream.
    pub inject_flush_error: Option<ErrorInjectHook>,
    /// Injects a Win32 error code when enumerating streams on a source file or folder.
    pub inject_stream_enum_error: Option<ErrorInjectHook>,
    /// Injects a Win32 error code when clearing a source delete mark during a move rollback.
    pub inject_clear_mark_error: Option<ErrorInjectHook>,
    /// Overrides the stream capability reported for a source folder being moved.
    pub source_dir_stream_support: Option<VolumeStreamSupport>,
    /// Fires after a moved link's destination was re-checked, right before the source delete.
    pub after_link_dest_check: Option<PathHook>,
    /// Injects `ERROR_PRIVILEGE_NOT_HELD` when creating a symlink reparse point.
    pub inject_symlink_privilege_denied: Option<ErrorInjectHook>,
    /// Overrides the per-item Recycle Bin availability pre-check for deterministic testing.
    pub can_recycle_override: Option<CanRecycleHook>,
}

/// Configuration for a single file operation run.
#[derive(Clone)]
pub struct FileOpOptions {
    pub unbuffered_threshold_bytes: u64,
    pub force_cross_volume: bool,
    pub owner_hwnd_raw: usize,
    /// Optional per-item verified `(parent_id, item_id)` snapshots captured before confirmation /
    /// queueing; when non-empty or when `require_identities` is true, every item MUST have a
    /// matching `Some(VerifiedIdentity)` or it is skipped (`IdentityUnavailable` / mismatch).
    pub expected_identities: Vec<Option<VerifiedIdentity>>,
    /// When true, a missing (`None`) identity entry is NEVER treated as an unchecked match: the
    /// item is skipped with `SkipReason::IdentityUnavailable`. Always set true for UI operations.
    pub require_identities: bool,
    #[cfg(any(test, feature = "test-hooks"))]
    pub hooks: FileOpTestHooks,
}

impl Default for FileOpOptions {
    fn default() -> Self {
        Self {
            unbuffered_threshold_bytes: DEFAULT_UNBUFFERED_THRESHOLD,
            force_cross_volume: false,
            owner_hwnd_raw: 0,
            expected_identities: Vec::new(),
            require_identities: false,
            #[cfg(any(test, feature = "test-hooks"))]
            hooks: FileOpTestHooks::default(),
        }
    }
}

/// Callbacks bridging the engine with either the UI thread or unit-test harnesses.
pub trait FileOpCallbacks {
    fn on_progress(&mut self, update: ProgressUpdate);
    fn on_prompt(&mut self, prompt: FileOpPrompt) -> PromptReply;
}

/// Non-interactive callbacks useful for tests and simple one-shot operations.
pub struct SimpleCallbacks<F> {
    pub prompt: F,
    pub progress_updates: Vec<ProgressUpdate>,
}

impl<F: FnMut(FileOpPrompt) -> PromptReply> SimpleCallbacks<F> {
    pub fn new(prompt: F) -> Self {
        Self {
            prompt,
            progress_updates: Vec::new(),
        }
    }
}

impl<F: FnMut(FileOpPrompt) -> PromptReply> FileOpCallbacks for SimpleCallbacks<F> {
    fn on_progress(&mut self, update: ProgressUpdate) {
        self.progress_updates.push(update);
    }

    fn on_prompt(&mut self, prompt: FileOpPrompt) -> PromptReply {
        (self.prompt)(prompt)
    }
}

struct OpRun<'a, C: FileOpCallbacks> {
    op_id: u64,
    kind: OpKind,
    cancel: Arc<AtomicBool>,
    options: &'a FileOpOptions,
    callbacks: &'a mut C,
    report: FileOpReport,
    items_done: u64,
    items_total: u64,
    bytes_done: u64,
    bytes_total: u64,
    temp_seq: u64,
    conflict_all: Option<ConflictChoice>,
    readonly_all: Option<bool>,
    last_progress: Instant,
    queued_ops: usize,
}

impl<'a, C: FileOpCallbacks> OpRun<'a, C> {
    fn new(
        op_id: u64,
        kind: OpKind,
        dst_display: Option<String>,
        cancel: Arc<AtomicBool>,
        options: &'a FileOpOptions,
        callbacks: &'a mut C,
        queued_ops: usize,
    ) -> Self {
        Self {
            op_id,
            kind,
            cancel,
            options,
            callbacks,
            report: FileOpReport::new(op_id, kind, dst_display),
            items_done: 0,
            items_total: 0,
            bytes_done: 0,
            bytes_total: 0,
            temp_seq: 0,
            conflict_all: None,
            readonly_all: None,
            last_progress: Instant::now() - PROGRESS_INTERVAL,
            queued_ops,
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn mark_cancelled(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.report.cancelled = true;
    }

    fn emit_progress(&mut self, current_item: &[u16], force: bool) {
        if force || self.last_progress.elapsed() >= PROGRESS_INTERVAL {
            self.last_progress = Instant::now();
            self.callbacks.on_progress(ProgressUpdate {
                op_id: self.op_id,
                kind: self.kind,
                current_item: current_item.to_vec(),
                items_done: self.items_done,
                items_total: self.items_total,
                bytes_done: self.bytes_done,
                bytes_total: self.bytes_total,
                queued_ops: self.queued_ops,
            });
        }
    }

    fn ask_conflict(
        &mut self,
        src_name: &[u16],
        dst_path_display: &[u16],
        src_is_dir: bool,
        dst_is_dir: bool,
    ) -> ConflictChoice {
        if let Some(choice) = self.conflict_all {
            return choice;
        }
        match self.callbacks.on_prompt(FileOpPrompt::Conflict {
            src_name: src_name.to_vec(),
            dst_path_display: dst_path_display.to_vec(),
            src_is_dir,
            dst_is_dir,
        }) {
            PromptReply::Conflict(d) => {
                if d.choice == ConflictChoice::Cancel {
                    self.mark_cancelled();
                    return ConflictChoice::Cancel;
                }
                if d.apply_to_all {
                    self.conflict_all = Some(d.choice);
                }
                d.choice
            }
            _ => {
                self.mark_cancelled();
                ConflictChoice::Cancel
            }
        }
    }

    fn ask_readonly(&mut self, item_display: &[u16], is_delete: bool) -> Option<bool> {
        if let Some(allow) = self.readonly_all {
            return Some(allow);
        }
        match self.callbacks.on_prompt(FileOpPrompt::ReadOnly {
            item_display: item_display.to_vec(),
            is_delete,
        }) {
            PromptReply::ReadOnly(d) => {
                if d.cancel {
                    self.mark_cancelled();
                    return None;
                }
                if d.apply_to_all {
                    self.readonly_all = Some(d.clear_readonly);
                }
                Some(d.clear_readonly)
            }
            _ => {
                self.mark_cancelled();
                None
            }
        }
    }

    fn next_temp_name(&mut self) -> Vec<u16> {
        self.temp_seq += 1;
        format!(".quad-explorer-{}-{}.tmp", self.op_id, self.temp_seq)
            .encode_utf16()
            .collect()
    }
}

/// RAII guard for an exclusive destination temporary file: deletes itself through its held handle
/// on drop unless explicitly marked `committed = true` after `FileRenameInformationEx` succeeds.
struct TempDestFile {
    handle: Option<WinHandle>,
    committed: bool,
}

impl TempDestFile {
    fn new(handle: WinHandle) -> Self {
        Self {
            handle: Some(handle),
            committed: false,
        }
    }

    fn handle(&self) -> &WinHandle {
        self.handle
            .as_ref()
            .unwrap_or_else(|| unreachable!("TempDestFile handle always present before drop"))
    }

    fn mark_committed(&mut self) {
        self.committed = true;
    }
}

impl Drop for TempDestFile {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take()
            && !self.committed
        {
            let _ = delete_by_handle_posix(&h);
        }
    }
}

// =================================================================================================
// Public operations: New Folder, Rename, Permanent Delete, Recycle Bin Delete, Copy, Move
// =================================================================================================

/// Creates a new directory strictly relative to `parent` (`FILE_CREATE`, never replaces).
pub fn create_new_folder(parent: &WidePath, folder_name: &[u16]) -> Result<WidePath, Error> {
    create_new_folder_cancellable(parent, folder_name, &AtomicBool::new(false))
}

/// Cancellable variant of `create_new_folder`: re-checks `cancel` right before creation commit.
pub fn create_new_folder_cancellable(
    parent: &WidePath,
    folder_name: &[u16],
    cancel: &AtomicBool,
) -> Result<WidePath, Error> {
    validate_user_entry_name(folder_name)?;
    if cancel.load(Ordering::Acquire) {
        return Err(Error::io(
            "new_folder",
            parent.join_child(folder_name).to_lossy_utf8(),
            995, // ERROR_OPERATION_ABORTED
        ));
    }
    let parent_cstr = parent.extended_cstr()?;
    let parent_h = open_existing_dir_follow(
        &parent_cstr,
        OpenAccess::DirCreateWrite,
        ShareMode::ReadWrite,
    )
    .map_err(|e| Error::io("new_folder", parent.to_lossy_utf8(), e.code()))?;
    if cancel.load(Ordering::Acquire) {
        return Err(Error::io(
            "new_folder",
            parent.join_child(folder_name).to_lossy_utf8(),
            995,
        ));
    }
    let _created = create_relative_dir_exclusive(
        &parent_h,
        folder_name,
        OpenAccess::DirHold,
        ShareMode::ReadWrite,
    )
    .map_err(|e| {
        Error::io(
            "new_folder",
            parent.join_child(folder_name).to_lossy_utf8(),
            e.code(),
        )
    })?;
    Ok(parent.join_child(folder_name))
}

/// Renames `old_name` to `new_name` inside `parent`, never overwriting a distinct existing item.
pub fn rename_entry(
    parent: &WidePath,
    old_name: &[u16],
    new_name: &[u16],
) -> Result<WidePath, Error> {
    rename_entry_verified(parent, old_name, new_name, None)
}

/// Renames `old_name` to `new_name` inside `parent`, verifying `expected_identity` when supplied
/// so a retargeted parent link or replaced item is never renamed by mistake.
pub fn rename_entry_verified(
    parent: &WidePath,
    old_name: &[u16],
    new_name: &[u16],
    expected_identity: Option<VerifiedIdentity>,
) -> Result<WidePath, Error> {
    rename_entry_verified_cancellable(
        parent,
        old_name,
        new_name,
        expected_identity,
        &AtomicBool::new(false),
    )
}

/// Cancellable variant of `rename_entry_verified`: re-checks `cancel` right before the rename commit.
pub fn rename_entry_verified_cancellable(
    parent: &WidePath,
    old_name: &[u16],
    new_name: &[u16],
    expected_identity: Option<VerifiedIdentity>,
    cancel: &AtomicBool,
) -> Result<WidePath, Error> {
    validate_single_child_name(old_name).map_err(|e| {
        Error::io(
            "rename",
            parent.join_child(old_name).to_lossy_utf8(),
            e.code(),
        )
    })?;
    validate_user_entry_name(new_name)?;
    if old_name == new_name {
        return Ok(parent.join_child(new_name));
    }
    if cancel.load(Ordering::Acquire) {
        return Err(Error::io(
            "rename",
            parent.join_child(old_name).to_lossy_utf8(),
            995,
        ));
    }

    let parent_cstr = parent.extended_cstr()?;
    let parent_h = open_existing_dir_follow(
        &parent_cstr,
        OpenAccess::DirCreateWrite,
        ShareMode::ReadWrite,
    )
    .map_err(|e| Error::io("rename", parent.to_lossy_utf8(), e.code()))?;
    if cancel.load(Ordering::Acquire) {
        return Err(Error::io(
            "rename",
            parent.join_child(old_name).to_lossy_utf8(),
            995,
        ));
    }

    if let Some(exp) = expected_identity {
        let ok = query_file_identity(&parent_h)
            .ok()
            .is_some_and(|pid| (pid.volume_serial, pid.file_id) == exp.parent_id);
        if !ok {
            return Err(Error::io(
                "rename",
                parent.join_child(old_name).to_lossy_utf8(),
                ERROR_FILE_NOT_FOUND,
            ));
        }
    }

    // Open item relative to parent with `FILE_OPEN_REPARSE_POINT` so renaming a link renames the
    // link itself, never its target.
    let item_h = open_relative_existing(
        &parent_h,
        old_name,
        OpenAccess::FileDeleteOnly,
        ShareMode::All,
        false,
    )
    .map_err(|e| {
        Error::io(
            "rename",
            parent.join_child(old_name).to_lossy_utf8(),
            e.code(),
        )
    })?;
    if cancel.load(Ordering::Acquire) {
        return Err(Error::io(
            "rename",
            parent.join_child(old_name).to_lossy_utf8(),
            995,
        ));
    }

    if let Some(exp) = expected_identity {
        let ok = query_file_identity(&item_h)
            .ok()
            .zip(query_attribute_tag(&item_h).ok())
            .is_some_and(|(iid, tag)| {
                (iid.volume_serial, iid.file_id) == exp.item_id
                    && tag.is_dir() == exp.is_dir
                    && tag.reparse_kind().is_name_surrogate() == exp.is_name_surrogate
            });
        if !ok {
            return Err(Error::io(
                "rename",
                parent.join_child(old_name).to_lossy_utf8(),
                ERROR_FILE_NOT_FOUND,
            ));
        }
    }

    // Case-only rename (`report.txt` -> `REPORT.txt`): same directory entry on NTFS.
    let case_only = equals_ignore_case(old_name, new_name);
    if !case_only
        && open_relative_existing(
            &parent_h,
            new_name,
            OpenAccess::ReparseRead,
            ShareMode::All,
            false,
        )
        .is_ok()
    {
        return Err(Error::io(
            "rename",
            parent.join_child(new_name).to_lossy_utf8(),
            ERROR_ALREADY_EXISTS,
        ));
    }
    if cancel.load(Ordering::Acquire) {
        return Err(Error::io(
            "rename",
            parent.join_child(old_name).to_lossy_utf8(),
            995,
        ));
    }

    rename_by_handle_relative(&item_h, &parent_h, new_name, false, false).map_err(|e| {
        Error::io(
            "rename",
            parent.join_child(new_name).to_lossy_utf8(),
            e.code(),
        )
    })?;
    Ok(parent.join_child(new_name))
}

/// Permanently deletes `items` `(parent_dir, child_name)` natively without the shell (§3).
/// Never traverses name-surrogate reparse points; opens every child relative to a held parent.
pub fn permanent_delete<C: FileOpCallbacks>(
    op_id: u64,
    items: &[(WidePath, Vec<u16>)],
    cancel: Arc<AtomicBool>,
    options: &FileOpOptions,
    callbacks: &mut C,
    queued_ops: usize,
) -> FileOpReport {
    let mut run = OpRun::new(
        op_id,
        OpKind::PermanentDelete,
        None,
        cancel,
        options,
        callbacks,
        queued_ops,
    );
    let (total_items, total_bytes) = scan_items_totals(items, &run.cancel);
    run.items_total = total_items;
    run.report.items_total = total_items;
    run.bytes_total = total_bytes;

    for (idx, (parent, name)) in items.iter().enumerate() {
        if run.is_cancelled() {
            run.report.cancelled = true;
            break;
        }
        let full = parent.join_child(name);
        run.emit_progress(name, false);
        let expected_id = match resolve_expected_identity(options, idx) {
            Ok(id) => id,
            Err(reason) => {
                run.report.skipped.push(SkippedItem {
                    path: full.to_lossy_utf8(),
                    reason,
                });
                continue;
            }
        };

        let parent_cstr = match parent.extended_cstr() {
            Ok(c) => c,
            Err(e) => {
                run.report.failed.push(FailedItem {
                    path: full.to_lossy_utf8(),
                    op: "delete",
                    code: err_code(&e),
                });
                continue;
            }
        };
        let parent_h =
            match open_existing_dir_follow(&parent_cstr, OpenAccess::DirHold, ShareMode::ReadWrite)
            {
                Ok(h) => h,
                Err(e) => {
                    run.report.failed.push(FailedItem {
                        path: full.to_lossy_utf8(),
                        op: "delete",
                        code: e.code(),
                    });
                    continue;
                }
            };
        if run.is_cancelled() {
            run.report.cancelled = true;
            break;
        }

        // Verify the parent handle identity matches what the user confirmed.
        if let Some(exp) = expected_id {
            match query_file_identity(&parent_h) {
                Ok(pid) if (pid.volume_serial, pid.file_id) == exp.parent_id => {}
                _ => {
                    run.report.skipped.push(SkippedItem {
                        path: full.to_lossy_utf8(),
                        reason: SkipReason::ParentSwappedOrIdChanged,
                    });
                    continue;
                }
            }
        }

        delete_child_relative(&parent_h, name, &full, None, None, expected_id, &mut run);
    }

    run.emit_progress(&[], true);
    run.report
}

fn delete_child_relative<C: FileOpCallbacks>(
    parent_h: &WinHandle,
    name: &[u16],
    full_path: &WidePath,
    expected_file_id: Option<i64>,
    expected_was_plain_dir: Option<bool>,
    expected_identity: Option<VerifiedIdentity>,
    run: &mut OpRun<'_, C>,
) -> bool {
    if run.is_cancelled() {
        run.report.cancelled = true;
        return false;
    }

    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = run.options.hooks.before_child_open {
        hook(&full_path.display_utf16());
    }
    if run.is_cancelled() {
        run.report.cancelled = true;
        return false;
    }

    let item_h = match open_relative_existing(
        parent_h,
        name,
        OpenAccess::DirHoldDelete,
        ShareMode::ReadWrite,
        false,
    ) {
        Ok(h) => h,
        Err(e) => {
            if e.code() == ERROR_FILE_NOT_FOUND || e.code() == ERROR_PATH_NOT_FOUND {
                return true;
            }
            run.report.failed.push(FailedItem {
                path: full_path.to_lossy_utf8(),
                op: "open_for_delete",
                code: e.code(),
            });
            return false;
        }
    };
    if run.is_cancelled() {
        run.report.cancelled = true;
        return false;
    }

    let tag = match query_attribute_tag(&item_h) {
        Ok(t) => t,
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: full_path.to_lossy_utf8(),
                op: "query_tag",
                code: e.code(),
            });
            return false;
        }
    };

    // Detect mid-operation or queued swap: verify kind and exact File ID before touching anything!
    if expected_was_plain_dir == Some(true) && tag.reparse_kind().is_name_surrogate() {
        run.report.skipped.push(SkippedItem {
            path: full_path.to_lossy_utf8(),
            reason: SkipReason::ParentSwappedOrIdChanged,
        });
        return false;
    }
    if let Some(exp) = expected_identity {
        match query_file_identity(&item_h) {
            Ok(actual_id)
                if (actual_id.volume_serial, actual_id.file_id) == exp.item_id
                    && tag.is_dir() == exp.is_dir
                    && tag.reparse_kind().is_name_surrogate() == exp.is_name_surrogate => {}
            _ => {
                run.report.skipped.push(SkippedItem {
                    path: full_path.to_lossy_utf8(),
                    reason: SkipReason::ParentSwappedOrIdChanged,
                });
                return false;
            }
        }
    }
    if let Some(exp_id) = expected_file_id
        && exp_id != 0
        && let Ok(actual_id) = query_file_identity(&item_h)
        && actual_id.file_index_64 != exp_id as u64
    {
        run.report.skipped.push(SkippedItem {
            path: full_path.to_lossy_utf8(),
            reason: SkipReason::ParentSwappedOrIdChanged,
        });
        return false;
    }

    if tag.reparse_kind().is_name_surrogate() {
        // NEVER traverse a name surrogate! Remove ONLY the link itself through `item_h`.
        return delete_verified_leaf(&item_h, tag, full_path, false, run);
    }

    if tag.is_dir() {
        // Ask about a read-only folder BEFORE touching or listing any of its children.
        // Declining or cancelling leaves the folder and all its children intact.
        let mut readonly_cleared = false;
        if tag.is_readonly() {
            match run.ask_readonly(&full_path.display_utf16(), true) {
                Some(true) => {
                    if run.is_cancelled() {
                        run.report.cancelled = true;
                        return false;
                    }
                    if let Err(e) = clear_readonly_on_handle(&item_h, tag.attrs) {
                        run.report.failed.push(FailedItem {
                            path: full_path.to_lossy_utf8(),
                            op: "clear_readonly",
                            code: e.code(),
                        });
                        return false;
                    }
                    readonly_cleared = true;
                }
                Some(false) => {
                    run.report.skipped.push(SkippedItem {
                        path: full_path.to_lossy_utf8(),
                        reason: SkipReason::ReadOnlyDeclined,
                    });
                    return false;
                }
                None => return false,
            }
        }

        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(ref hook) = run.options.hooks.after_dir_verified {
            hook(&full_path.display_utf16());
        }
        if run.is_cancelled() {
            run.report.cancelled = true;
            return false;
        }

        let children = match list_dir_children_with_ids(&item_h, &run.cancel) {
            Ok(c) => c,
            Err(e) => {
                if run.is_cancelled() {
                    run.report.cancelled = true;
                } else {
                    run.report.failed.push(FailedItem {
                        path: full_path.to_lossy_utf8(),
                        op: "list_dir",
                        code: e.code(),
                    });
                }
                return false;
            }
        };

        let mut all_children_deleted = true;
        for child in children {
            if run.is_cancelled() {
                run.report.cancelled = true;
                return false;
            }
            let child_path = full_path.join_child(&child.name);
            let was_plain_dir = (child.attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
                && (child.attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0;
            run.emit_progress(&child.name, false);
            if !delete_child_relative(
                &item_h,
                &child.name,
                &child_path,
                Some(child.file_id),
                Some(was_plain_dir),
                None,
                run,
            ) {
                all_children_deleted = false;
            }
        }

        if !all_children_deleted || run.is_cancelled() {
            if run.is_cancelled() {
                run.report.cancelled = true;
            }
            return false;
        }
        delete_verified_leaf(&item_h, tag, full_path, readonly_cleared, run)
    } else {
        delete_verified_leaf(&item_h, tag, full_path, false, run)
    }
}

fn delete_verified_leaf<C: FileOpCallbacks>(
    handle: &WinHandle,
    tag: AttributeTagInfo,
    full_path: &WidePath,
    readonly_already_cleared: bool,
    run: &mut OpRun<'_, C>,
) -> bool {
    if run.is_cancelled() {
        run.report.cancelled = true;
        return false;
    }
    if tag.is_readonly() && !readonly_already_cleared {
        match run.ask_readonly(&full_path.display_utf16(), true) {
            Some(true) => {
                if run.is_cancelled() {
                    run.report.cancelled = true;
                    return false;
                }
                if let Err(e) = clear_readonly_on_handle(handle, tag.attrs) {
                    run.report.failed.push(FailedItem {
                        path: full_path.to_lossy_utf8(),
                        op: "clear_readonly",
                        code: e.code(),
                    });
                    return false;
                }
            }
            Some(false) => {
                run.report.skipped.push(SkippedItem {
                    path: full_path.to_lossy_utf8(),
                    reason: SkipReason::ReadOnlyDeclined,
                });
                return false;
            }
            None => return false, // cancelled
        }
    }

    if run.is_cancelled() {
        run.report.cancelled = true;
        return false;
    }

    match delete_by_handle_posix(handle) {
        Ok(()) => {
            run.items_done += 1;
            run.report.succeeded += 1;
            true
        }
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: full_path.to_lossy_utf8(),
                op: "delete",
                code: e.code(),
            });
            false
        }
    }
}

fn clear_readonly_on_handle(handle: &WinHandle, current_attrs: u32) -> Result<(), WinError> {
    let mut new_attrs = current_attrs & !FILE_ATTRIBUTE_READONLY;
    if new_attrs == 0 {
        new_attrs = 0x80; // FILE_ATTRIBUTE_NORMAL
    }
    set_basic_info(
        handle,
        &BasicFileInfo {
            creation_time: 0,
            last_access_time: 0,
            last_write_time: 0,
            change_time: 0,
            attrs: new_attrs,
        },
    )
}

/// Checks whether `full_path` can safely be sent to the Windows Recycle Bin (§3.2).
pub fn can_item_recycle(full_path: &WidePath, options: &FileOpOptions) -> bool {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref pred) = options.hooks.can_recycle_override {
        return pred(full_path);
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = options;

    if full_path.is_network() {
        return false;
    }
    // Never strip `\\?\` from a verbatim-only path (trailing dot/space, DOS device name, etc.).
    if full_path.plain_shell_cstr().is_none() {
        return false;
    }
    // Resolve the actual parent handle's final path so a folder reached via a link to a remote
    // share is never misclassified as recyclable.
    let check_path = full_path.parent().unwrap_or_else(|| full_path.clone());
    let Ok(ext) = check_path.extended_cstr() else {
        return false;
    };
    let Ok(h) = open_existing_dir_follow(&ext, OpenAccess::ReparseRead, ShareMode::All) else {
        return false;
    };
    let Ok(final_p) = final_path_of(&h) else {
        return false;
    };
    if final_path_is_local(&final_p) != Some(true) {
        return false;
    }
    // Extract the resolved drive root (`X:\`) from `final_p` (`\\?\X:\...`).
    if final_p.len() < 6 {
        return false;
    }
    let Ok(root_cstr) = WideCString::from_utf16(&[final_p[4], b':' as u16, b'\\' as u16]) else {
        return false;
    };
    can_volume_recycle(&root_cstr)
}

/// Builds a plain shell-safe `X:\...` path from a verified parent `final_path_of` (`\\?\X:\...`)
/// and a single child component, returning `None` if stripping `\\?\` would alter path semantics.
fn verified_plain_shell_child(parent_final: &[u16], leaf_name: &[u16]) -> Option<WideCString> {
    let mut joined = Vec::with_capacity(parent_final.len() + 1 + leaf_name.len());
    joined.extend_from_slice(parent_final);
    if joined.last() != Some(&(b'\\' as u16)) {
        joined.push(b'\\' as u16);
    }
    joined.extend_from_slice(leaf_name);
    let plain = crate::path::plain_drive_path(&joined)?;
    WideCString::from_utf16(plain).ok()
}

/// Checks whether a verified resolved `(parent_final, leaf_name)` can safely be sent to the
/// Windows Recycle Bin (§3.2): a local volume with a Recycle Bin, and (for a file of
/// `file_size`) not larger than that bin can hold.
fn can_verified_item_recycle(
    full_path: &WidePath,
    parent_final: &[u16],
    verified_plain: Option<&WideCString>,
    file_size: Option<u64>,
    options: &FileOpOptions,
) -> bool {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref pred) = options.hooks.can_recycle_override {
        return pred(full_path);
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = options;

    if full_path.is_network() || verified_plain.is_none() {
        return false;
    }
    if final_path_is_local(parent_final) != Some(true) || parent_final.len() < 6 {
        return false;
    }
    let Ok(root_cstr) = WideCString::from_utf16(&[parent_final[4], b':' as u16, b'\\' as u16])
    else {
        return false;
    };
    can_volume_recycle(&root_cstr)
        && !file_size.is_some_and(|size| exceeds_recycle_capacity(&root_cstr, size))
}

/// Verified candidate bound to its resolved parent/item File IDs.
struct VerifiedRecycleCandidate {
    orig_parent: WidePath,
    leaf_name: Vec<u16>,
    display_path: String,
    expected_id: VerifiedIdentity,
}

/// True when the item holds no named data streams (or its volume has none). A list that cannot
/// be read counts as having streams.
fn has_no_named_streams(h: &WinHandle) -> bool {
    match query_volume_stream_support(h) {
        VolumeStreamSupport::Unsupported => true,
        VolumeStreamSupport::Supported => {
            enumerate_streams(h).is_ok_and(|l| l.iter().all(|st| is_default_data_stream(&st.name)))
        }
        VolumeStreamSupport::Unknown => false,
    }
}

/// Asks the user about items the Recycle Bin cannot take and acts on the answer: skip them, or
/// delete them permanently, each bound to its verified identity. `tally` is (skipped, deleted
/// permanently, failed). Returns false when the user cancelled the whole operation.
fn consent_non_recyclable<C: FileOpCallbacks>(
    run: &mut OpRun<'_, C>,
    op_id: u64,
    items: &[(WidePath, Vec<u16>)],
    ids: Vec<Option<VerifiedIdentity>>,
    queued_ops: usize,
    tally: (&mut u64, &mut u64, &mut u64),
) -> bool {
    let display_list: Vec<Vec<u16>> = items
        .iter()
        .map(|(p, n)| p.join_child(n).display_utf16())
        .collect();
    let choice = match run.callbacks.on_prompt(FileOpPrompt::NonRecyclable {
        items: display_list,
    }) {
        PromptReply::NonRecyclable(d) => d,
        _ => NonRecyclableDecision::Cancel,
    };
    if run.is_cancelled() || choice == NonRecyclableDecision::Cancel {
        run.mark_cancelled();
        return false;
    }
    if choice == NonRecyclableDecision::SkipAll {
        *tally.0 += items.len() as u64;
        for (p, n) in items {
            run.report.skipped.push(SkippedItem {
                path: p.join_child(n).to_lossy_utf8(),
                reason: SkipReason::NotRecyclable,
            });
        }
        return true;
    }
    let mut perm_opts = run.options.clone();
    perm_opts.require_identities =
        run.options.require_identities || ids.iter().any(Option::is_some);
    perm_opts.expected_identities = ids;
    let perm_report = permanent_delete(
        op_id,
        items,
        Arc::clone(&run.cancel),
        &perm_opts,
        run.callbacks,
        queued_ops,
    );
    *tally.1 += perm_report.succeeded;
    *tally.2 += perm_report.failed.len() as u64;
    *tally.0 += perm_report.skipped.len() as u64;
    run.report.skipped.extend(perm_report.skipped);
    run.report.failed.extend(perm_report.failed);
    if perm_report.cancelled {
        run.mark_cancelled();
    }
    true
}

/// Deletes `items` to the Windows Recycle Bin with pre-check, verified parent/item identity binding
/// across confirmation dialogs, and exact `IFileOperationProgressSink` accounting (§3.2).
pub fn recycle_bin_delete<C: FileOpCallbacks>(
    op_id: u64,
    items: &[(WidePath, Vec<u16>)],
    cancel: Arc<AtomicBool>,
    options: &FileOpOptions,
    callbacks: &mut C,
    queued_ops: usize,
) -> FileOpReport {
    let mut run = OpRun::new(
        op_id,
        OpKind::RecycleBinDelete,
        None,
        cancel,
        options,
        callbacks,
        queued_ops,
    );
    run.items_total = items.len() as u64;
    run.report.items_total = items.len() as u64;

    let mut recyclable: Vec<VerifiedRecycleCandidate> = Vec::new();
    let mut non_recyclable: Vec<(WidePath, Vec<u16>)> = Vec::new();
    let mut non_recyclable_ids: Vec<Option<VerifiedIdentity>> = Vec::new();
    let mut precheck_skipped = 0u64;
    let mut precheck_perm_ok = 0u64;
    let mut precheck_perm_failed = 0u64;

    for (idx, (parent, name)) in items.iter().enumerate() {
        if run.is_cancelled() {
            run.mark_cancelled();
            break;
        }
        let full = parent.join_child(name);
        let expected_from_caller = match resolve_expected_identity(options, idx) {
            Ok(id) => id,
            Err(reason) => {
                precheck_skipped += 1;
                run.report.skipped.push(SkippedItem {
                    path: full.to_lossy_utf8(),
                    reason,
                });
                continue;
            }
        };

        // Open and verify parent + child handles right now so both recyclable and non-recyclable
        // paths are bound to exact File IDs and resolved final paths.
        let verified_snapshot = (|| -> Option<(VerifiedIdentity, Vec<u16>, Option<u64>, bool)> {
            let parent_cstr = parent.extended_cstr().ok()?;
            let parent_h =
                open_existing_dir_follow(&parent_cstr, OpenAccess::DirHold, ShareMode::ReadWrite)
                    .ok()?;
            let parent_id = query_file_identity(&parent_h).ok()?;
            let parent_final = final_path_of(&parent_h).ok()?;
            let item_h = open_relative_existing(
                &parent_h,
                name,
                OpenAccess::ReparseRead,
                ShareMode::All,
                false,
            )
            .ok()?;
            let item_id = query_file_identity(&item_h).ok()?;
            if item_id.file_id == [0u8; 16] || parent_id.file_id == [0u8; 16] {
                return None;
            }
            let item_tag = query_attribute_tag(&item_h).ok()?;
            // Folders are not sized here; the shell's own decision is checked in `PreDeleteItem`.
            let file_size = if item_tag.is_dir() || item_tag.reparse_kind().is_name_surrogate() {
                None
            } else {
                Some(query_file_size(&item_h).ok()?)
            };
            // A folder's named streams are data the shell's protection does not cover (a
            // childless folder is deleted as one item): such a folder, or one whose streams cannot
            // be listed, needs the user's consent in our dialog instead.
            let dir_without_streams = !item_tag.is_dir() || has_no_named_streams(&item_h);
            Some((
                VerifiedIdentity::from_handles(parent_id, item_id, item_tag),
                parent_final,
                file_size,
                dir_without_streams,
            ))
        })();

        if let Some(exp) = expected_from_caller {
            let matches = verified_snapshot
                .as_ref()
                .is_some_and(|(actual, _, _, _)| *actual == exp);
            if !matches {
                precheck_skipped += 1;
                run.report.skipped.push(SkippedItem {
                    path: full.to_lossy_utf8(),
                    reason: SkipReason::ParentSwappedOrIdChanged,
                });
                continue;
            }
        }

        if let Some((verified_id, parent_final, file_size, dir_without_streams)) = verified_snapshot
        {
            let verified_plain = verified_plain_shell_child(&parent_final, name);
            if dir_without_streams
                && can_verified_item_recycle(
                    &full,
                    &parent_final,
                    verified_plain.as_ref(),
                    file_size,
                    options,
                )
                && verified_plain.is_some()
            {
                recyclable.push(VerifiedRecycleCandidate {
                    orig_parent: parent.clone(),
                    leaf_name: name.clone(),
                    display_path: full.to_lossy_utf8(),
                    expected_id: verified_id,
                });
                continue;
            }
            non_recyclable.push((parent.clone(), name.clone()));
            non_recyclable_ids.push(Some(verified_id));
        } else {
            non_recyclable.push((parent.clone(), name.clone()));
            non_recyclable_ids.push(expected_from_caller);
        }
    }

    if run.is_cancelled() {
        run.mark_cancelled();
        let reached = precheck_skipped as usize;
        run.report.recycle = Some(RecycleAccounting {
            skipped: precheck_skipped,
            not_reached: items.len().saturating_sub(reached) as u64,
            aborted: true,
            ..Default::default()
        });
        run.emit_progress(&[], true);
        return run.report;
    }

    if !non_recyclable.is_empty()
        && !consent_non_recyclable(
            &mut run,
            op_id,
            &non_recyclable,
            non_recyclable_ids,
            queued_ops,
            (
                &mut precheck_skipped,
                &mut precheck_perm_ok,
                &mut precheck_perm_failed,
            ),
        )
    {
        run.report.recycle = Some(RecycleAccounting {
            skipped: precheck_skipped,
            not_reached: (non_recyclable.len() + recyclable.len()) as u64,
            aborted: true,
            ..Default::default()
        });
        run.emit_progress(&[], true);
        return run.report;
    }

    // Re-verify EVERY recyclable item's parent handle AND child File ID right before handing
    // verified final paths to `IFileOperation::DeleteItems`, and pin BOTH the parent handle AND
    // each target item handle (opened with `FILE_READ_DATA`/`DELETE` and `ShareMode::ReadWrite`,
    // NO `FILE_SHARE_DELETE`) across PIDL parsing and into `PreDeleteItem` so external code cannot
    // delete, rename, or replace the verified target before shell handoff!
    let mut pinned_items: Vec<PinnedRecycleItem> = Vec::with_capacity(recyclable.len());
    let mut unreached_due_to_cancel = 0usize;
    // Folders that gained a named stream (or whose streams cannot be listed) since the pre-check.
    let mut late_non_recyclable: Vec<(WidePath, Vec<u16>)> = Vec::new();
    let mut late_ids: Vec<Option<VerifiedIdentity>> = Vec::new();
    // `recyclable` index of each pinned item.
    let mut pinned_cands: Vec<usize> = Vec::with_capacity(recyclable.len());

    if !recyclable.is_empty() && !run.is_cancelled() {
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(ref hook) = run.options.hooks.before_shell_recycle {
            hook(&[]);
        }

        for (idx, cand) in recyclable.iter().enumerate() {
            if run.is_cancelled() {
                run.mark_cancelled();
                unreached_due_to_cancel = recyclable.len().saturating_sub(idx);
                break;
            }
            let recheck_parent = cand.orig_parent.extended_cstr().ok().and_then(|c| {
                open_existing_dir_follow(&c, OpenAccess::DirHold, ShareMode::ReadWrite).ok()
            });
            let Some(parent_h) = recheck_parent else {
                precheck_skipped += 1;
                run.report.skipped.push(SkippedItem {
                    path: cand.display_path.clone(),
                    reason: SkipReason::ParentSwappedOrIdChanged,
                });
                continue;
            };
            let parent_ok = query_file_identity(&parent_h)
                .ok()
                .is_some_and(|pid| (pid.volume_serial, pid.file_id) == cand.expected_id.parent_id);
            if !parent_ok {
                precheck_skipped += 1;
                run.report.skipped.push(SkippedItem {
                    path: cand.display_path.clone(),
                    reason: SkipReason::ParentSwappedOrIdChanged,
                });
                continue;
            }
            let Ok(parent_final) = final_path_of(&parent_h) else {
                precheck_skipped += 1;
                run.report.skipped.push(SkippedItem {
                    path: cand.display_path.clone(),
                    reason: SkipReason::ParentSwappedOrIdChanged,
                });
                continue;
            };
            let Some(verified_plain) = verified_plain_shell_child(&parent_final, &cand.leaf_name)
            else {
                precheck_skipped += 1;
                run.report.skipped.push(SkippedItem {
                    path: cand.display_path.clone(),
                    reason: SkipReason::ParentSwappedOrIdChanged,
                });
                continue;
            };

            // Open with `FileRead` and read + delete sharing (no write sharing): the handle stays
            // bound to the verified object through the shell's delete, which may move or delete it
            // but not rewrite it. Fall back to an attributes-only handle (binds identity, blocks
            // nothing) for read-denied ACLs or items held open for writing.
            let item_h = match open_relative_existing(
                &parent_h,
                &cand.leaf_name,
                OpenAccess::FileRead,
                ShareMode::ReadDelete,
                false,
            ) {
                Ok(h) => Some(h),
                Err(e)
                    if e.code() == ERROR_ACCESS_DENIED || e.code() == ERROR_SHARING_VIOLATION =>
                {
                    open_relative_existing(
                        &parent_h,
                        &cand.leaf_name,
                        OpenAccess::ReparseRead,
                        ShareMode::All,
                        false,
                    )
                    .ok()
                }
                Err(_) => None,
            };
            let Some(item_h) = item_h else {
                precheck_skipped += 1;
                run.report.skipped.push(SkippedItem {
                    path: cand.display_path.clone(),
                    reason: SkipReason::ParentSwappedOrIdChanged,
                });
                continue;
            };
            let item_ok = (|| {
                let iid = query_file_identity(&item_h).ok()?;
                let tag = query_attribute_tag(&item_h).ok()?;
                Some(
                    (iid.volume_serial, iid.file_id) == cand.expected_id.item_id
                        && tag.is_dir() == cand.expected_id.is_dir
                        && tag.reparse_kind().is_name_surrogate()
                            == cand.expected_id.is_name_surrogate,
                )
            })()
            .unwrap_or(false);
            if !item_ok {
                precheck_skipped += 1;
                run.report.skipped.push(SkippedItem {
                    path: cand.display_path.clone(),
                    reason: SkipReason::ParentSwappedOrIdChanged,
                });
                continue;
            }
            // The streams can change while a dialog or the queue waits: check them again on the
            // held handle, and send such a folder to the user's consent instead of the shell.
            if cand.expected_id.is_dir && !has_no_named_streams(&item_h) {
                late_non_recyclable.push((cand.orig_parent.clone(), cand.leaf_name.clone()));
                late_ids.push(Some(cand.expected_id));
                continue;
            }

            pinned_cands.push(idx);
            pinned_items.push(PinnedRecycleItem {
                plain_path: verified_plain,
                item_handle: item_h,
                parent_handle: parent_h,
                expected_item_id: cand.expected_id.item_id,
                expected_is_dir: cand.expected_id.is_dir,
                expected_is_surrogate: cand.expected_id.is_name_surrogate,
            });
        }
    } else if !recyclable.is_empty() && run.is_cancelled() {
        unreached_due_to_cancel = recyclable.len();
    }
    // A dialog is a wait too: after each one, every folder still pinned is checked again. The
    // shell gets the items only after a check pass that opened no dialog.
    while !late_non_recyclable.is_empty() {
        if !consent_non_recyclable(
            &mut run,
            op_id,
            &late_non_recyclable,
            std::mem::take(&mut late_ids),
            queued_ops,
            (
                &mut precheck_skipped,
                &mut precheck_perm_ok,
                &mut precheck_perm_failed,
            ),
        ) {
            unreached_due_to_cancel += late_non_recyclable.len() + pinned_items.len();
            pinned_items.clear();
            break;
        }
        late_non_recyclable.clear();
        let mut i = 0;
        while i < pinned_items.len() {
            if pinned_items[i].expected_is_dir
                && !has_no_named_streams(&pinned_items[i].item_handle)
            {
                pinned_items.remove(i);
                let cand = &recyclable[pinned_cands.remove(i)];
                late_non_recyclable.push((cand.orig_parent.clone(), cand.leaf_name.clone()));
                late_ids.push(Some(cand.expected_id));
            } else {
                i += 1;
            }
        }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    if !pinned_items.is_empty()
        && let Some(ref hook) = run.options.hooks.after_recycle_verify_before_shell_parse
    {
        hook(pinned_items[0].plain_path.as_slice_without_nul());
    }

    let submitted_count = pinned_items.len();
    let shell_res = if pinned_items.is_empty() || run.is_cancelled() {
        let was_cancelled = run.is_cancelled();
        if was_cancelled {
            run.mark_cancelled();
        }
        drop(pinned_items);
        ShellRecycleResult {
            aborted: was_cancelled,
            overall_hr: 0,
            ..Default::default()
        }
    } else {
        let _com = match ComInit::sta() {
            Ok(c) => Some(c),
            Err(e) => {
                run.report.failed.push(FailedItem {
                    path: "Recycle Bin".to_string(),
                    op: "com_init",
                    code: e.code(),
                });
                None
            }
        };
        if _com.is_some() {
            let mut r = recycle_bin_delete_items(
                options.owner_hwnd_raw,
                pinned_items,
                Arc::clone(&run.cancel),
                None,
            );
            // The batches before the failed setup still count, with their guards and unknowns.
            if let Some(e) = r.setup_error {
                run.report.failed.push(FailedItem {
                    path: "Recycle Bin".to_string(),
                    op: "recycle_bin",
                    code: e.code(),
                });
                r.aborted |= run.is_cancelled();
                if r.overall_hr == 0 {
                    r.overall_hr = e.code() as i32;
                }
            }
            r
        } else {
            drop(pinned_items);
            ShellRecycleResult {
                aborted: false,
                overall_hr: -1,
                ..Default::default()
            }
        }
    };

    for replaced in &shell_res.replaced_after_check {
        run.report.failed.push(FailedItem {
            path: String::from_utf16_lossy(&replaced.path),
            op: "recycle_item_replaced",
            code: 13, // ERROR_INVALID_DATA
        });
    }
    for refused in &shell_res.refused_not_recyclable {
        run.report.skipped.push(SkippedItem {
            path: String::from_utf16_lossy(refused),
            reason: SkipReason::NotRecyclable,
        });
    }
    for mismatched in &shell_res.identity_mismatches {
        run.report.skipped.push(SkippedItem {
            path: String::from_utf16_lossy(mismatched),
            reason: SkipReason::ParentSwappedOrIdChanged,
        });
    }

    let mut accounting = classify_recycle_results(
        submitted_count,
        precheck_skipped,
        precheck_perm_ok,
        precheck_perm_failed,
        &shell_res,
    );
    accounting.not_reached = accounting
        .not_reached
        .saturating_add(unreached_due_to_cancel as u64);
    run.report.succeeded = accounting.recycled + accounting.deleted_permanently;
    run.report.cancelled = accounting.aborted || run.is_cancelled();
    run.report.recycle = Some(accounting);
    run.emit_progress(&[], true);
    run.report
}

/// Copies `items` `(src_parent, src_name)` into `dst_dir` (§3).
pub fn copy_items<C: FileOpCallbacks>(
    op_id: u64,
    items: &[(WidePath, Vec<u16>)],
    dst_dir: &WidePath,
    cancel: Arc<AtomicBool>,
    options: &FileOpOptions,
    callbacks: &mut C,
    queued_ops: usize,
) -> FileOpReport {
    transfer_items(
        op_id,
        OpKind::Copy,
        items,
        dst_dir,
        cancel,
        options,
        callbacks,
        queued_ops,
    )
}

/// Moves `items` `(src_parent, src_name)` into `dst_dir` (§3).
/// Uses atomic same-volume rename when on the same volume, or the 5-step verified cross-volume
/// move engine across volumes (or when `options.force_cross_volume` is true).
pub fn move_items<C: FileOpCallbacks>(
    op_id: u64,
    items: &[(WidePath, Vec<u16>)],
    dst_dir: &WidePath,
    cancel: Arc<AtomicBool>,
    options: &FileOpOptions,
    callbacks: &mut C,
    queued_ops: usize,
) -> FileOpReport {
    transfer_items(
        op_id,
        OpKind::Move,
        items,
        dst_dir,
        cancel,
        options,
        callbacks,
        queued_ops,
    )
}

#[allow(clippy::too_many_arguments)]
fn transfer_items<C: FileOpCallbacks>(
    op_id: u64,
    kind: OpKind,
    items: &[(WidePath, Vec<u16>)],
    dst_dir: &WidePath,
    cancel: Arc<AtomicBool>,
    options: &FileOpOptions,
    callbacks: &mut C,
    queued_ops: usize,
) -> FileOpReport {
    let mut run = OpRun::new(
        op_id,
        kind,
        Some(dst_dir.to_lossy_utf8()),
        cancel,
        options,
        callbacks,
        queued_ops,
    );

    let dst_cstr = match dst_dir.extended_cstr() {
        Ok(c) => c,
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: dst_dir.to_lossy_utf8(),
                op: "open_dest",
                code: err_code(&e),
            });
            return run.report;
        }
    };
    let dst_root_h =
        match open_existing_dir_follow(&dst_cstr, OpenAccess::DirCreateWrite, ShareMode::ReadWrite)
        {
            Ok(h) => h,
            Err(e) => {
                run.report.failed.push(FailedItem {
                    path: dst_dir.to_lossy_utf8(),
                    op: "open_dest",
                    code: e.code(),
                });
                return run.report;
            }
        };

    // Collect destination ancestor identities once to guard against copying/moving a folder into itself.
    let dst_ancestors = collect_ancestor_identities(dst_dir);

    let (total_items, total_bytes) = scan_items_totals(items, &run.cancel);
    run.items_total = total_items;
    run.report.items_total = total_items;
    run.bytes_total = total_bytes;

    for (idx, (src_parent, src_name)) in items.iter().enumerate() {
        if run.is_cancelled() {
            run.report.cancelled = true;
            break;
        }
        let src_full = src_parent.join_child(src_name);
        run.emit_progress(src_name, false);
        let expected_id = match resolve_expected_identity(options, idx) {
            Ok(id) => id,
            Err(reason) => {
                run.report.skipped.push(SkippedItem {
                    path: src_full.to_lossy_utf8(),
                    reason,
                });
                continue;
            }
        };

        let src_parent_cstr = match src_parent.extended_cstr() {
            Ok(c) => c,
            Err(e) => {
                run.report.failed.push(FailedItem {
                    path: src_full.to_lossy_utf8(),
                    op: "open_source_parent",
                    code: err_code(&e),
                });
                continue;
            }
        };
        let src_parent_h = match open_existing_dir_follow(
            &src_parent_cstr,
            OpenAccess::DirHold,
            ShareMode::ReadWrite,
        ) {
            Ok(h) => h,
            Err(e) => {
                run.report.failed.push(FailedItem {
                    path: src_full.to_lossy_utf8(),
                    op: "open_source_parent",
                    code: e.code(),
                });
                continue;
            }
        };
        if run.is_cancelled() {
            run.report.cancelled = true;
            break;
        }

        // Verify the source parent handle matches the confirmed identity before acting.
        if let Some(exp) = expected_id {
            match query_file_identity(&src_parent_h) {
                Ok(pid) if (pid.volume_serial, pid.file_id) == exp.parent_id => {}
                _ => {
                    run.report.skipped.push(SkippedItem {
                        path: src_full.to_lossy_utf8(),
                        reason: SkipReason::ParentSwappedOrIdChanged,
                    });
                    continue;
                }
            }
        }

        let is_move = kind == OpKind::Move;
        let same_vol = is_move
            && !options.force_cross_volume
            && same_volume(&src_parent_h, &dst_root_h).unwrap_or(false);

        if same_vol {
            move_item_same_volume(
                &src_parent_h,
                src_name,
                &src_full,
                &dst_root_h,
                dst_dir,
                None,
                None,
                expected_id,
                &dst_ancestors,
                &mut run,
            );
        } else {
            transfer_entry_relative(
                &src_parent_h,
                src_name,
                &src_full,
                &dst_root_h,
                dst_dir,
                is_move,
                None,
                None,
                expected_id,
                &dst_ancestors,
                &mut run,
            );
        }
    }

    run.emit_progress(&[], true);
    run.report
}

fn collect_ancestor_identities(path: &WidePath) -> HashSet<(u64, [u8; 16])> {
    let mut set = HashSet::new();
    let mut cur = Some(path.clone());
    while let Some(p) = cur {
        if let Ok(cstr) = p.extended_cstr()
            && let Ok(h) = open_existing_dir_follow(&cstr, OpenAccess::ReparseRead, ShareMode::All)
            && let Ok(id) = query_file_identity(&h)
        {
            set.insert((id.volume_serial, id.file_id));
        }
        cur = p.parent();
    }
    set
}

#[allow(clippy::too_many_arguments)]
fn move_item_same_volume<C: FileOpCallbacks>(
    src_parent_h: &WinHandle,
    src_name: &[u16],
    src_full: &WidePath,
    dst_parent_h: &WinHandle,
    dst_parent_path: &WidePath,
    expected_file_id: Option<i64>,
    expected_was_plain_dir: Option<bool>,
    expected_identity: Option<VerifiedIdentity>,
    dst_ancestors: &HashSet<(u64, [u8; 16])>,
    run: &mut OpRun<'_, C>,
) {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = run.options.hooks.before_child_open {
        hook(&src_full.display_utf16());
    }
    if run.is_cancelled() {
        run.report.cancelled = true;
        return;
    }

    // Open with `DirHoldDelete` + `ShareMode::ReadWrite` (NO `FILE_SHARE_DELETE`) so if this item
    // is a directory we merge directly through this verified handle without ever closing & reopening!
    // Fall back to `FileDeleteOnly` if a file's ACL denies `FILE_READ_DATA` / `FILE_LIST_DIRECTORY`.
    let src_h = match open_relative_existing(
        src_parent_h,
        src_name,
        OpenAccess::DirHoldDelete,
        ShareMode::ReadWrite,
        false,
    )
    .or_else(|e| {
        if e.code() == ERROR_ACCESS_DENIED {
            open_relative_existing(
                src_parent_h,
                src_name,
                OpenAccess::FileDeleteOnly,
                ShareMode::ReadWrite,
                false,
            )
        } else {
            Err(e)
        }
    }) {
        Ok(h) => h,
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: src_full.to_lossy_utf8(),
                op: "open_for_move",
                code: e.code(),
            });
            return;
        }
    };
    let src_tag = match query_attribute_tag(&src_h) {
        Ok(t) => t,
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: src_full.to_lossy_utf8(),
                op: "query_tag",
                code: e.code(),
            });
            return;
        }
    };
    let src_id = match query_file_identity(&src_h) {
        Ok(id) => id,
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: src_full.to_lossy_utf8(),
                op: "query_id",
                code: e.code(),
            });
            return;
        }
    };

    // Verify confirmed / enumerated File ID and kind before moving or merging.
    if expected_was_plain_dir == Some(true) && src_tag.reparse_kind().is_name_surrogate() {
        run.report.skipped.push(SkippedItem {
            path: src_full.to_lossy_utf8(),
            reason: SkipReason::ParentSwappedOrIdChanged,
        });
        return;
    }
    if let Some(exp) = expected_identity
        && ((src_id.volume_serial, src_id.file_id) != exp.item_id
            || src_tag.is_dir() != exp.is_dir
            || src_tag.reparse_kind().is_name_surrogate() != exp.is_name_surrogate)
    {
        run.report.skipped.push(SkippedItem {
            path: src_full.to_lossy_utf8(),
            reason: SkipReason::ParentSwappedOrIdChanged,
        });
        return;
    }
    if let Some(exp_id) = expected_file_id
        && exp_id != 0
        && src_id.file_index_64 != exp_id as u64
    {
        run.report.skipped.push(SkippedItem {
            path: src_full.to_lossy_utf8(),
            reason: SkipReason::ParentSwappedOrIdChanged,
        });
        return;
    }

    if src_tag.is_dir()
        && !src_tag.reparse_kind().is_name_surrogate()
        && dst_ancestors.contains(&(src_id.volume_serial, src_id.file_id))
    {
        run.report.skipped.push(SkippedItem {
            path: src_full.to_lossy_utf8(),
            reason: SkipReason::CannotMoveIntoSelf,
        });
        return;
    }

    let mut target_name = src_name.to_vec();
    let mut replace = false;
    let mut ignore_readonly = false;
    let mut renaming = false;

    let src_is_dir = src_tag.is_dir() && !src_tag.reparse_kind().is_name_surrogate();

    // Open any conflicting destination: when source is a directory, request `DirCreateWrite` +
    // `ShareMode::ReadWrite` so a folder merge reuses THIS exact verified handle without closing
    // and reopening by name; for files/links, probe with `ReparseRead`.
    let existing_opt = if src_is_dir {
        open_relative_existing(
            dst_parent_h,
            &target_name,
            OpenAccess::DirCreateWrite,
            ShareMode::ReadWrite,
            false,
        )
        .or_else(|_| {
            open_relative_existing(
                dst_parent_h,
                &target_name,
                OpenAccess::ReparseRead,
                ShareMode::All,
                false,
            )
        })
        .ok()
    } else {
        open_relative_existing(
            dst_parent_h,
            &target_name,
            OpenAccess::ReparseRead,
            ShareMode::All,
            false,
        )
        .ok()
    };

    if let Some(existing_h) = existing_opt {
        let existing_id = query_file_identity(&existing_h).ok();
        let existing_tag = query_attribute_tag(&existing_h).ok();
        let dst_is_dir =
            existing_tag.is_some_and(|t| t.is_dir() && !t.reparse_kind().is_name_surrogate());

        if existing_id.is_some_and(|eid| {
            eid.volume_serial == src_id.volume_serial && eid.file_id == src_id.file_id
        }) {
            run.report.skipped.push(SkippedItem {
                path: src_full.to_lossy_utf8(),
                reason: SkipReason::SameFile,
            });
            return;
        }

        let dst_display = dst_parent_path.join_child(&target_name).display_utf16();
        match run.ask_conflict(src_name, &dst_display, src_is_dir, dst_is_dir) {
            ConflictChoice::Cancel => return,
            ConflictChoice::Skip => {
                run.report.skipped.push(SkippedItem {
                    path: src_full.to_lossy_utf8(),
                    reason: SkipReason::UserSkipped,
                });
                return;
            }
            ConflictChoice::Rename => {
                renaming = true;
            }
            ConflictChoice::Overwrite => {
                if src_is_dir && dst_is_dir {
                    // Keep the ALREADY OPEN verified `src_h` and `existing_h` handles
                    // — NEVER close and reopen by name!
                    let dst_sub_path = dst_parent_path.join_child(&target_name);
                    merge_dir_same_volume(
                        &src_h,
                        src_tag,
                        src_full,
                        &existing_h,
                        &dst_sub_path,
                        dst_ancestors,
                        run,
                    );
                    return;
                }
                if dst_is_dir {
                    run.report.skipped.push(SkippedItem {
                        path: src_full.to_lossy_utf8(),
                        reason: SkipReason::TargetIsDirectory,
                    });
                    return;
                }
                if existing_tag.is_some_and(|t| t.is_readonly()) {
                    match run.ask_readonly(&dst_display, false) {
                        Some(true) => ignore_readonly = true,
                        Some(false) => {
                            run.report.skipped.push(SkippedItem {
                                path: src_full.to_lossy_utf8(),
                                reason: SkipReason::ReadOnlyDeclined,
                            });
                            return;
                        }
                        None => return,
                    }
                }
                replace = true;
            }
        }
        // Release `existing_h` before `FileRenameInformationEx` replaces or renames alongside it.
        drop(existing_h);
    }

    if run.is_cancelled() {
        run.report.cancelled = true;
        return;
    }

    if renaming {
        let is_dir = src_tag.is_dir() && !src_tag.reparse_kind().is_name_surrogate();
        for n in 2..=10_000u32 {
            if run.is_cancelled() {
                run.report.cancelled = true;
                return;
            }
            target_name = numbered_rename_candidate(src_name, is_dir, n);
            match rename_by_handle_relative(&src_h, dst_parent_h, &target_name, false, false) {
                Ok(()) => {
                    run.items_done += 1;
                    run.report.succeeded += 1;
                    return;
                }
                Err(e) if e.code() == ERROR_ALREADY_EXISTS || e.code() == ERROR_FILE_EXISTS => {
                    continue;
                }
                Err(e) => {
                    run.report.failed.push(FailedItem {
                        path: src_full.to_lossy_utf8(),
                        op: "move",
                        code: e.code(),
                    });
                    return;
                }
            }
        }
        run.report.failed.push(FailedItem {
            path: src_full.to_lossy_utf8(),
            op: "move",
            code: ERROR_ALREADY_EXISTS,
        });
        return;
    }

    if run.is_cancelled() {
        run.report.cancelled = true;
        return;
    }
    match rename_by_handle_relative(&src_h, dst_parent_h, &target_name, replace, ignore_readonly) {
        Ok(()) => {
            run.items_done += 1;
            run.report.succeeded += 1;
        }
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: src_full.to_lossy_utf8(),
                op: "move",
                code: e.code(),
            });
        }
    }
}

fn merge_dir_same_volume<C: FileOpCallbacks>(
    src_dir_h: &WinHandle,
    src_tag: AttributeTagInfo,
    src_full: &WidePath,
    dst_dir_h: &WinHandle,
    dst_sub_path: &WidePath,
    dst_ancestors: &HashSet<(u64, [u8; 16])>,
    run: &mut OpRun<'_, C>,
) {
    // Ask about a read-only source folder BEFORE moving its children out.
    if src_tag.is_readonly() {
        match run.ask_readonly(&src_full.display_utf16(), true) {
            Some(true) => {
                if run.is_cancelled() {
                    run.report.cancelled = true;
                    return;
                }
                if let Err(e) = clear_readonly_on_handle(src_dir_h, src_tag.attrs) {
                    run.report.failed.push(FailedItem {
                        path: src_full.to_lossy_utf8(),
                        op: "clear_readonly",
                        code: e.code(),
                    });
                    return;
                }
            }
            Some(false) => {
                run.report.skipped.push(SkippedItem {
                    path: src_full.to_lossy_utf8(),
                    reason: SkipReason::ReadOnlyDeclined,
                });
                return;
            }
            None => return,
        }
    }

    // Check & copy any named folder streams on `src_dir_h` before deleting it.
    let vol_streams = source_dir_stream_support(src_dir_h, run);
    let raw_streams = match enumerate_streams_with_hook(src_dir_h, src_full, run) {
        Ok(list) => list,
        Err(e) => {
            if vol_streams == VolumeStreamSupport::Supported
                || vol_streams == VolumeStreamSupport::Unknown
            {
                run.report.failed.push(FailedItem {
                    path: src_full.to_lossy_utf8(),
                    op: "enumerate_dir_streams",
                    code: e.code(),
                });
                return;
            }
            Vec::new()
        }
    };
    let mut src_dir_streams: Vec<(Vec<u16>, WinHandle)> = Vec::new();
    let mut dst_dir_streams: Vec<WinHandle> = Vec::new();
    let mut written_dir_streams: Vec<StreamManifestEntry> = Vec::new();
    let mut stream_collision = false;
    for st in &raw_streams {
        if is_default_data_stream(&st.name) {
            continue;
        }
        if run.is_cancelled() {
            run.report.cancelled = true;
            return;
        }
        let Ok(sh) = open_relative_stream_existing(
            src_dir_h,
            &st.name,
            OpenAccess::StreamRead,
            ShareMode::ReadDelete,
        ) else {
            run.report.skipped.push(SkippedItem {
                path: src_full.to_lossy_utf8(),
                reason: SkipReason::SourceBusy,
            });
            return;
        };
        let dh = match create_relative_stream_exclusive(
            dst_dir_h,
            &st.name,
            OpenAccess::StreamWrite,
            ShareMode::ReadDelete,
        ) {
            Ok(h) => h,
            Err(e) if e.code() == ERROR_ALREADY_EXISTS || e.code() == ERROR_FILE_EXISTS => {
                // Never truncate an existing destination directory stream: keep both destination
                // and source streams untouched and report the collision as a partial move.
                stream_collision = true;
                continue;
            }
            Err(_) => {
                run.report.partial_moves.push(PartialMoveItem {
                    src: src_full.to_lossy_utf8(),
                    dst: dst_sub_path.to_lossy_utf8(),
                    reason: PartialMoveReason::StreamSetChanged,
                });
                return;
            }
        };
        let sz = query_file_size(&sh).unwrap_or(0);
        let n = match copy_stream_data(&sh, &dh, sz, false, src_full, false, run) {
            Ok(n) => n,
            Err(CopyStreamErr::Cancelled) => {
                run.report.cancelled = true;
                return;
            }
            Err(CopyStreamErr::Io(code)) => {
                run.report.failed.push(FailedItem {
                    path: src_full.to_lossy_utf8(),
                    op: "copy_dir_stream",
                    code,
                });
                return;
            }
        };
        if let Err(e) = flush_handle_with_hook(&dh, src_full, run) {
            run.report.failed.push(FailedItem {
                path: dst_sub_path.to_lossy_utf8(),
                op: "flush_dest",
                code: e.code(),
            });
            return;
        }
        match verify_streams_equal(&sh, &dh, n, false, &run.cancel) {
            Ok(_) => {}
            Err(CopyStreamErr::Cancelled) => {
                run.report.cancelled = true;
                return;
            }
            Err(CopyStreamErr::Io(code)) => {
                run.report.failed.push(FailedItem {
                    path: dst_sub_path.to_lossy_utf8(),
                    op: "verify_dir_stream",
                    code,
                });
                return;
            }
        }
        written_dir_streams.push(StreamManifestEntry::new(&st.name, n));
        src_dir_streams.push((st.name.clone(), sh));
        dst_dir_streams.push(dh);
    }
    written_dir_streams.sort();

    let Ok(children) = list_dir_children_with_ids(src_dir_h, &run.cancel) else {
        return;
    };
    for child in children {
        if run.is_cancelled() {
            run.report.cancelled = true;
            return;
        }
        let child_src = src_full.join_child(&child.name);
        let was_plain_dir = (child.attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
            && (child.attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0;
        // Pass enumerated `child.file_id` and `was_plain_dir` into the recursive move.
        move_item_same_volume(
            src_dir_h,
            &child.name,
            &child_src,
            dst_dir_h,
            dst_sub_path,
            Some(child.file_id),
            Some(was_plain_dir),
            None,
            dst_ancestors,
            run,
        );
    }
    if stream_collision {
        run.report.partial_moves.push(PartialMoveItem {
            src: src_full.to_lossy_utf8(),
            dst: dst_sub_path.to_lossy_utf8(),
            reason: PartialMoveReason::StreamCollision,
        });
        drop(src_dir_streams);
        drop(dst_dir_streams);
        return;
    }
    // Confirm streams unchanged and directory empty before marking delete-pending, then re-verify
    // through the delete-pending handle so no late folder stream can be lost.
    if !run.is_cancelled() {
        let partial = |run: &mut OpRun<'_, C>, reason: PartialMoveReason| {
            run.report.partial_moves.push(PartialMoveItem {
                src: src_full.to_lossy_utf8(),
                dst: dst_sub_path.to_lossy_utf8(),
                reason,
            });
        };
        // `Err` = the stream list cannot be proven (enumeration failed or capability Unknown).
        let check_dir_streams = |run: &mut OpRun<'_, C>| -> Result<bool, ()> {
            match vol_streams {
                VolumeStreamSupport::Unsupported => Ok(true),
                VolumeStreamSupport::Unknown => Err(()),
                VolumeStreamSupport::Supported => {
                    let list =
                        enumerate_streams_with_hook(src_dir_h, src_full, run).map_err(|_| ())?;
                    let mut cur: Vec<StreamManifestEntry> = list
                        .into_iter()
                        .filter(|s| !is_default_data_stream(&s.name))
                        .map(|s| StreamManifestEntry::new(&s.name, s.size))
                        .collect();
                    cur.sort();
                    Ok(cur == written_dir_streams)
                }
            }
        };
        let stream_reason = |r: Result<bool, ()>| {
            if r.is_err() {
                PartialMoveReason::StreamListUnavailable
            } else {
                PartialMoveReason::StreamSetChanged
            }
        };
        let pre = check_dir_streams(run);
        if pre != Ok(true) {
            partial(run, stream_reason(pre));
        } else if !list_dir_children_with_ids(src_dir_h, &run.cancel)
            .is_ok_and(|rem| rem.is_empty())
        {
            // Children that stayed behind were already reported individually.
            if run.is_cancelled() {
                run.report.cancelled = true;
            }
        } else if run.is_cancelled() {
            run.report.cancelled = true;
        } else if let Err(e) = set_delete_pending_classic(src_dir_h, true) {
            partial(
                run,
                if e.code() == ERROR_DIR_NOT_EMPTY {
                    PartialMoveReason::NonEmptySourceDir
                } else {
                    PartialMoveReason::SourceDeleteFailed(e.code())
                },
            );
        } else {
            #[cfg(any(test, feature = "test-hooks"))]
            if let Some(ref hook) = run.options.hooks.after_delete_mark_before_recheck {
                hook(&src_full.display_utf16());
            }
            let post = check_dir_streams(run);
            // Re-read cancellation AFTER the blocking re-enumeration.
            let cancelled = run.is_cancelled();
            if post == Ok(true) && !cancelled {
                if let Err(e) = delete_by_handle_posix(src_dir_h) {
                    // The classic mark is still set; clear it so the outcome is known.
                    match clear_delete_mark(src_dir_h, src_full, run) {
                        Err(ce) => report_uncertain_source(run, src_full, dst_sub_path, ce.code()),
                        Ok(()) => partial(run, PartialMoveReason::SourceDeleteFailed(e.code())),
                    }
                }
            } else if let Err(ce) = clear_delete_mark(src_dir_h, src_full, run) {
                report_uncertain_source(run, src_full, dst_sub_path, ce.code());
            } else if cancelled {
                run.report.cancelled = true;
            } else {
                partial(run, stream_reason(post));
            }
        }
    }
    drop(src_dir_streams);
    drop(dst_dir_streams);
}

/// Recursive copy or cross-volume move strictly through verified parent handles (§3).
/// Returns `true` iff the source item was completely transferred (and removed if `is_move`).
#[allow(clippy::too_many_arguments)]
fn transfer_entry_relative<C: FileOpCallbacks>(
    src_parent_h: &WinHandle,
    src_name: &[u16],
    src_full: &WidePath,
    dst_parent_h: &WinHandle,
    dst_parent_path: &WidePath,
    is_move: bool,
    expected_file_id: Option<i64>,
    expected_was_plain_dir: Option<bool>,
    expected_identity: Option<VerifiedIdentity>,
    dst_ancestors: &HashSet<(u64, [u8; 16])>,
    run: &mut OpRun<'_, C>,
) -> bool {
    if run.is_cancelled() {
        run.report.cancelled = true;
        return false;
    }

    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = run.options.hooks.before_child_open {
        hook(&src_full.display_utf16());
    }
    if run.is_cancelled() {
        run.report.cancelled = true;
        return false;
    }

    // First probe attributes/reparse tag/ID with `FILE_OPEN_REPARSE_POINT` (never follow links!).
    let probe_access = if is_move {
        OpenAccess::DirHoldDelete
    } else {
        OpenAccess::DirHold
    };
    let probe_share = ShareMode::ReadWrite;
    let probe_h =
        match open_relative_existing(src_parent_h, src_name, probe_access, probe_share, false) {
            Ok(h) => h,
            Err(e) => {
                if is_move
                    && (e.code() == ERROR_SHARING_VIOLATION || e.code() == ERROR_LOCK_VIOLATION)
                {
                    run.report.skipped.push(SkippedItem {
                        path: src_full.to_lossy_utf8(),
                        reason: SkipReason::SourceBusy,
                    });
                    return false;
                }
                // Regular files reject `FILE_LIST_DIRECTORY` on some FSes; fall back to file open.
                match open_relative_existing(
                    src_parent_h,
                    src_name,
                    OpenAccess::ReparseRead,
                    ShareMode::All,
                    false,
                ) {
                    Ok(h) => h,
                    Err(e2) => {
                        run.report.failed.push(FailedItem {
                            path: src_full.to_lossy_utf8(),
                            op: "open_source",
                            code: e2.code(),
                        });
                        return false;
                    }
                }
            }
        };

    let tag = match query_attribute_tag(&probe_h) {
        Ok(t) => t,
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: src_full.to_lossy_utf8(),
                op: "query_tag",
                code: e.code(),
            });
            return false;
        }
    };

    // Guard against mid-operation swaps (§3).
    if expected_was_plain_dir == Some(true) && tag.reparse_kind().is_name_surrogate() {
        run.report.skipped.push(SkippedItem {
            path: src_full.to_lossy_utf8(),
            reason: SkipReason::ParentSwappedOrIdChanged,
        });
        return false;
    }
    let src_id = match query_file_identity(&probe_h) {
        Ok(id) => id,
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: src_full.to_lossy_utf8(),
                op: "query_id",
                code: e.code(),
            });
            return false;
        }
    };
    if let Some(exp) = expected_identity
        && ((src_id.volume_serial, src_id.file_id) != exp.item_id
            || tag.is_dir() != exp.is_dir
            || tag.reparse_kind().is_name_surrogate() != exp.is_name_surrogate)
    {
        run.report.skipped.push(SkippedItem {
            path: src_full.to_lossy_utf8(),
            reason: SkipReason::ParentSwappedOrIdChanged,
        });
        return false;
    }
    if let Some(exp_id) = expected_file_id
        && exp_id != 0
        && src_id.file_index_64 != exp_id as u64
    {
        run.report.skipped.push(SkippedItem {
            path: src_full.to_lossy_utf8(),
            reason: SkipReason::ParentSwappedOrIdChanged,
        });
        return false;
    }

    // Encrypted (EFS) check BEFORE touching destination (§3 lines 436-442).
    if tag.is_encrypted() {
        run.report.skipped.push(SkippedItem {
            path: src_full.to_lossy_utf8(),
            reason: SkipReason::EncryptedEfs,
        });
        return false;
    }

    // Name-surrogate reparse points: NEVER traverse!
    match tag.reparse_kind() {
        ReparseKind::UnknownSurrogate(raw_tag) => {
            run.report.skipped.push(SkippedItem {
                path: src_full.to_lossy_utf8(),
                reason: SkipReason::UnknownNameSurrogate(raw_tag),
            });
            return false;
        }
        ReparseKind::MountPoint => {
            return transfer_junction(
                &probe_h,
                tag,
                src_name,
                src_full,
                dst_parent_h,
                dst_parent_path,
                is_move,
                run,
            );
        }
        ReparseKind::Symlink => {
            return transfer_symlink(
                &probe_h,
                tag,
                src_name,
                src_full,
                dst_parent_h,
                dst_parent_path,
                is_move,
                run,
            );
        }
        ReparseKind::None | ReparseKind::NonSurrogate(_) => {}
    }

    if tag.is_dir() {
        if dst_ancestors.contains(&(src_id.volume_serial, src_id.file_id)) {
            run.report.skipped.push(SkippedItem {
                path: src_full.to_lossy_utf8(),
                reason: SkipReason::CannotMoveIntoSelf,
            });
            return false;
        }
        transfer_directory_tree(
            probe_h,
            tag,
            src_name,
            src_full,
            dst_parent_h,
            dst_parent_path,
            is_move,
            dst_ancestors,
            run,
        )
    } else {
        // Release probe handle before opening the file with exact read/move share mode, carrying
        // the exact 128-bit identity we just verified so a swap in between is rejected!
        drop(probe_h);
        transfer_regular_file(
            src_parent_h,
            src_name,
            src_full,
            dst_parent_h,
            dst_parent_path,
            is_move,
            expected_file_id,
            Some((src_id.volume_serial, src_id.file_id)),
            run,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn transfer_directory_tree<C: FileOpCallbacks>(
    src_dir_h: WinHandle,
    src_tag: AttributeTagInfo,
    src_name: &[u16],
    src_full: &WidePath,
    dst_parent_h: &WinHandle,
    dst_parent_path: &WidePath,
    is_move: bool,
    dst_ancestors: &HashSet<(u64, [u8; 16])>,
    run: &mut OpRun<'_, C>,
) -> bool {
    let mut target_name = src_name.to_vec();
    let mut created_new_dir = false;
    let dst_dir_h = match create_relative_dir_exclusive(
        dst_parent_h,
        &target_name,
        OpenAccess::DirCreateWrite,
        ShareMode::ReadWrite,
    ) {
        Ok(h) => {
            created_new_dir = true;
            h
        }
        Err(e) if e.code() == ERROR_ALREADY_EXISTS || e.code() == ERROR_FILE_EXISTS => {
            let existing = open_relative_existing(
                dst_parent_h,
                &target_name,
                OpenAccess::DirCreateWrite,
                ShareMode::ReadWrite,
                false,
            );
            let dst_is_dir = existing
                .as_ref()
                .ok()
                .and_then(|h| query_attribute_tag(h).ok())
                .is_some_and(|t| t.is_dir() && !t.reparse_kind().is_name_surrogate());
            let dst_display = dst_parent_path.join_child(&target_name).display_utf16();

            match run.ask_conflict(src_name, &dst_display, true, dst_is_dir) {
                ConflictChoice::Cancel => return false,
                ConflictChoice::Skip => {
                    run.report.skipped.push(SkippedItem {
                        path: src_full.to_lossy_utf8(),
                        reason: SkipReason::UserSkipped,
                    });
                    return false;
                }
                ConflictChoice::Overwrite => {
                    if !dst_is_dir {
                        run.report.skipped.push(SkippedItem {
                            path: src_full.to_lossy_utf8(),
                            reason: SkipReason::ReplaceNotSupported,
                        });
                        return false;
                    }
                    match existing {
                        Ok(h) => h,
                        Err(err) => {
                            run.report.failed.push(FailedItem {
                                path: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
                                op: "open_dest_dir",
                                code: err.code(),
                            });
                            return false;
                        }
                    }
                }
                ConflictChoice::Rename => {
                    drop(existing);
                    let mut created = None;
                    for n in 2..=10_000u32 {
                        let cand = numbered_rename_candidate(src_name, true, n);
                        match create_relative_dir_exclusive(
                            dst_parent_h,
                            &cand,
                            OpenAccess::DirCreateWrite,
                            ShareMode::ReadWrite,
                        ) {
                            Ok(h) => {
                                target_name = cand;
                                created_new_dir = true;
                                created = Some(h);
                                break;
                            }
                            Err(err)
                                if err.code() == ERROR_ALREADY_EXISTS
                                    || err.code() == ERROR_FILE_EXISTS =>
                            {
                                continue;
                            }
                            Err(err) => {
                                run.report.failed.push(FailedItem {
                                    path: dst_parent_path.join_child(&cand).to_lossy_utf8(),
                                    op: "create_dir",
                                    code: err.code(),
                                });
                                return false;
                            }
                        }
                    }
                    let Some(h) = created else {
                        return false;
                    };
                    h
                }
            }
        }
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
                op: "create_dir",
                code: e.code(),
            });
            return false;
        }
    };

    let dst_sub_path = dst_parent_path.join_child(&target_name);
    let dst_parent_id = query_file_identity(dst_parent_h).ok();
    let dst_dir_id = query_file_identity(&dst_dir_h).ok();

    // Inspect, lock, copy, flush, and verify any named ADS on the source folder.
    let src_dir_vol_streams = source_dir_stream_support(&src_dir_h, run);
    let src_dir_streams_res = enumerate_streams_with_hook(&src_dir_h, src_full, run);
    let raw_dir_streams: Vec<StreamInfo> = match src_dir_streams_res {
        Ok(list) => list,
        Err(e) => {
            if src_dir_vol_streams == VolumeStreamSupport::Supported
                || (is_move && src_dir_vol_streams == VolumeStreamSupport::Unknown)
            {
                run.report.failed.push(FailedItem {
                    path: src_full.to_lossy_utf8(),
                    op: "enumerate_dir_streams",
                    code: e.code(),
                });
                return false;
            }
            Vec::new()
        }
    };

    let dir_stream_share = if is_move {
        ShareMode::ReadDelete
    } else {
        ShareMode::All
    };
    let mut named_dir_src_streams: Vec<(Vec<u16>, WinHandle)> = Vec::new();
    for st in &raw_dir_streams {
        if is_default_data_stream(&st.name) {
            continue;
        }
        match open_relative_stream_existing(
            &src_dir_h,
            &st.name,
            OpenAccess::StreamRead,
            dir_stream_share,
        ) {
            Ok(sh) => named_dir_src_streams.push((st.name.clone(), sh)),
            Err(e) => {
                if is_move
                    && (e.code() == ERROR_SHARING_VIOLATION || e.code() == ERROR_LOCK_VIOLATION)
                {
                    run.report.skipped.push(SkippedItem {
                        path: src_full.to_lossy_utf8(),
                        reason: SkipReason::SourceBusy,
                    });
                } else {
                    run.report.failed.push(FailedItem {
                        path: src_full.to_lossy_utf8(),
                        op: "open_dir_stream",
                        code: e.code(),
                    });
                }
                return false;
            }
        }
    }

    let mut dst_dir_stream_handles: Vec<(Vec<u16>, WinHandle)> = Vec::new();
    let mut written_dir_entries: Vec<StreamManifestEntry> = Vec::new();
    let mut written_dir_hashes: Vec<VerifiedStreamHash> = Vec::new();
    let mut dir_streams_all_copied = true;
    let mut dir_stream_collision = false;
    for (st_name, st_src_h) in &named_dir_src_streams {
        if run.is_cancelled() {
            run.report.cancelled = true;
            return false;
        }
        let st_dst_h = match create_relative_stream_exclusive(
            &dst_dir_h,
            st_name,
            OpenAccess::StreamWrite,
            ShareMode::ReadDelete,
        ) {
            Ok(h) => h,
            Err(e)
                if !created_new_dir
                    && (e.code() == ERROR_ALREADY_EXISTS || e.code() == ERROR_FILE_EXISTS) =>
            {
                // Never truncate an existing destination directory stream: leave it untouched and
                // report the collision (partial move on move, skipped on copy).
                dir_stream_collision = true;
                dir_streams_all_copied = false;
                if !is_move {
                    run.report.skipped.push(SkippedItem {
                        path: dst_sub_path.to_lossy_utf8(),
                        reason: SkipReason::ReplaceNotSupported,
                    });
                }
                continue;
            }
            Err(e) => {
                if is_move
                    && (e.code() == ERROR_INVALID_PARAMETER
                        || e.code() == ERROR_NOT_SUPPORTED
                        || e.code() == ERROR_INVALID_FUNCTION)
                {
                    // Destination volume does not support folder ADS: keep source folder as partial move!
                    dir_streams_all_copied = false;
                    continue;
                }
                run.report.failed.push(FailedItem {
                    path: dst_sub_path.to_lossy_utf8(),
                    op: "create_dest_dir_stream",
                    code: e.code(),
                });
                return false;
            }
        };
        let st_size = query_file_size(st_src_h).unwrap_or(0);
        match copy_stream_data(st_src_h, &st_dst_h, st_size, false, src_full, false, run) {
            Ok(n) => {
                if let Err(fe) = flush_handle_with_hook(&st_dst_h, src_full, run) {
                    run.report.failed.push(FailedItem {
                        path: dst_sub_path.to_lossy_utf8(),
                        op: "flush_dest_dir_stream",
                        code: fe.code(),
                    });
                    return false;
                }
                if is_move {
                    match verify_streams_equal(st_src_h, &st_dst_h, n, false, &run.cancel) {
                        Ok(hash) => {
                            written_dir_hashes.push(VerifiedStreamHash::new(st_name, n, hash));
                        }
                        Err(err) => {
                            match err {
                                CopyStreamErr::Cancelled => run.report.cancelled = true,
                                CopyStreamErr::Io(code) => run.report.failed.push(FailedItem {
                                    path: src_full.to_lossy_utf8(),
                                    op: "verify_dir_stream",
                                    code,
                                }),
                            }
                            return false;
                        }
                    }
                }
                written_dir_entries.push(StreamManifestEntry::new(st_name, n));
                dst_dir_stream_handles.push((st_name.clone(), st_dst_h));
            }
            Err(CopyStreamErr::Cancelled) => return false,
            Err(CopyStreamErr::Io(code)) => {
                run.report.failed.push(FailedItem {
                    path: src_full.to_lossy_utf8(),
                    op: "copy_dir_stream",
                    code,
                });
                return false;
            }
        }
    }
    written_dir_entries.sort();
    written_dir_hashes.sort();

    let children = match list_dir_children_with_ids(&src_dir_h, &run.cancel) {
        Ok(c) => c,
        Err(e) => {
            if run.is_cancelled() {
                run.report.cancelled = true;
            } else {
                run.report.failed.push(FailedItem {
                    path: src_full.to_lossy_utf8(),
                    op: "list_dir",
                    code: e.code(),
                });
            }
            return false;
        }
    };

    let mut all_ok = true;
    for child in children {
        if run.is_cancelled() {
            run.report.cancelled = true;
            all_ok = false;
            break;
        }
        let child_src = src_full.join_child(&child.name);
        let was_plain_dir = (child.attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
            && (child.attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0;
        run.emit_progress(&child.name, false);
        if !transfer_entry_relative(
            &src_dir_h,
            &child.name,
            &child_src,
            &dst_dir_h,
            &dst_sub_path,
            is_move,
            Some(child.file_id),
            Some(was_plain_dir),
            None,
            dst_ancestors,
            run,
        ) {
            all_ok = false;
        }
    }

    if is_move {
        let record_created_dir =
            |run: &mut OpRun<'_, C>, dst_streams: &mut Vec<(Vec<u16>, WinHandle)>| {
                dst_streams.clear();
                if created_new_dir && let (Some(pid), Some(did)) = (dst_parent_id, dst_dir_id) {
                    let Ok(basic) = query_basic_info(&dst_dir_h) else {
                        return;
                    };
                    let expected_streams = match query_volume_stream_support(&dst_dir_h) {
                        VolumeStreamSupport::Unsupported => ExpectedStreams::UnsupportedVolume,
                        VolumeStreamSupport::Supported => {
                            // Verify current destination directory stream set matches our verified
                            // hashes; if stream enumeration fails, emit NO cleanup record so the
                            // folder is left safely in place.
                            let Ok(list) = enumerate_streams(&dst_dir_h) else {
                                return;
                            };
                            let mut cur: Vec<StreamManifestEntry> = list
                                .into_iter()
                                .filter(|s| !is_default_data_stream(&s.name))
                                .map(|s| StreamManifestEntry::new(&s.name, s.size))
                                .collect();
                            cur.sort();
                            if cur != written_dir_entries {
                                return;
                            }
                            ExpectedStreams::Verified(written_dir_hashes.clone())
                        }
                        VolumeStreamSupport::Unknown => return,
                    };
                    run.report.unmoved_created_copies.push(CreatedDestRecord {
                        parent: dst_parent_path.clone(),
                        parent_identity: (pid.volume_serial, pid.file_id),
                        leaf_name: target_name.clone(),
                        item_identity: (did.volume_serial, did.file_id),
                        is_dir: true,
                        expected_size: 0,
                        expected_change_time: basic.change_time,
                        expected_last_write_time: basic.last_write_time,
                        expected_main_sha256: None,
                        expected_streams,
                        expected_was_readonly: (basic.attrs & FILE_ATTRIBUTE_READONLY) != 0,
                    });
                }
            };

        if !all_ok || run.is_cancelled() {
            if run.is_cancelled() {
                run.report.cancelled = true;
            }
            record_created_dir(run, &mut dst_dir_stream_handles);
            return false;
        }

        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(ref hook) = run.options.hooks.before_dir_move_delete {
            hook(&src_full.display_utf16());
        }
        if run.is_cancelled() {
            run.report.cancelled = true;
            record_created_dir(run, &mut dst_dir_stream_handles);
            return false;
        }

        if !dir_streams_all_copied {
            run.report.partial_moves.push(PartialMoveItem {
                src: src_full.to_lossy_utf8(),
                dst: dst_sub_path.to_lossy_utf8(),
                reason: if dir_stream_collision {
                    PartialMoveReason::StreamCollision
                } else {
                    PartialMoveReason::StreamSetChanged
                },
            });
            record_created_dir(run, &mut dst_dir_stream_handles);
            return false;
        }

        // `Err` = the stream list cannot be proven (enumeration failed or capability Unknown).
        let verify_src_dir_streams = |run: &mut OpRun<'_, C>| -> Result<bool, ()> {
            match src_dir_vol_streams {
                VolumeStreamSupport::Unsupported => return Ok(true),
                VolumeStreamSupport::Unknown => return Err(()),
                VolumeStreamSupport::Supported => {}
            }
            let Ok(list) = enumerate_streams_with_hook(&src_dir_h, src_full, run) else {
                return Err(());
            };
            let mut cur: Vec<StreamManifestEntry> = list
                .into_iter()
                .filter(|s| !is_default_data_stream(&s.name))
                .map(|s| StreamManifestEntry::new(&s.name, s.size))
                .collect();
            cur.sort();
            Ok(cur == written_dir_entries)
        };

        // Step 5 pre-check before marking delete-pending.
        match verify_src_dir_streams(run) {
            Ok(true) => {}
            Ok(false) => {
                run.report.partial_moves.push(PartialMoveItem {
                    src: src_full.to_lossy_utf8(),
                    dst: dst_sub_path.to_lossy_utf8(),
                    reason: PartialMoveReason::StreamSetChanged,
                });
                record_created_dir(run, &mut dst_dir_stream_handles);
                return false;
            }
            Err(()) => {
                run.report.partial_moves.push(PartialMoveItem {
                    src: src_full.to_lossy_utf8(),
                    dst: dst_sub_path.to_lossy_utf8(),
                    reason: PartialMoveReason::StreamListUnavailable,
                });
                record_created_dir(run, &mut dst_dir_stream_handles);
                return false;
            }
        }

        match list_dir_children_with_ids(&src_dir_h, &run.cancel) {
            Ok(rem) if rem.is_empty() => {
                if src_tag.is_readonly() {
                    match run.ask_readonly(&src_full.display_utf16(), true) {
                        Some(true) => {
                            if run.is_cancelled() {
                                run.report.cancelled = true;
                                record_created_dir(run, &mut dst_dir_stream_handles);
                                return false;
                            }
                            if let Err(e) = clear_readonly_on_handle(&src_dir_h, src_tag.attrs) {
                                run.report.partial_moves.push(PartialMoveItem {
                                    src: src_full.to_lossy_utf8(),
                                    dst: dst_sub_path.to_lossy_utf8(),
                                    reason: PartialMoveReason::SourceDeleteFailed(e.code()),
                                });
                                return false;
                            }
                        }
                        Some(false) => {
                            run.report.partial_moves.push(PartialMoveItem {
                                src: src_full.to_lossy_utf8(),
                                dst: dst_sub_path.to_lossy_utf8(),
                                reason: PartialMoveReason::ReadOnlyDeclined,
                            });
                            return false;
                        }
                        None => {
                            record_created_dir(run, &mut dst_dir_stream_handles);
                            return false;
                        }
                    }
                    // Re-check folder streams and children after user approval dialog.
                    let again = verify_src_dir_streams(run);
                    if again != Ok(true) {
                        run.report.partial_moves.push(PartialMoveItem {
                            src: src_full.to_lossy_utf8(),
                            dst: dst_sub_path.to_lossy_utf8(),
                            reason: if again.is_err() {
                                PartialMoveReason::StreamListUnavailable
                            } else {
                                PartialMoveReason::StreamSetChanged
                            },
                        });
                        record_created_dir(run, &mut dst_dir_stream_handles);
                        return false;
                    }
                    if !list_dir_children_with_ids(&src_dir_h, &run.cancel)
                        .is_ok_and(|r| r.is_empty())
                    {
                        run.report.partial_moves.push(PartialMoveItem {
                            src: src_full.to_lossy_utf8(),
                            dst: dst_sub_path.to_lossy_utf8(),
                            reason: PartialMoveReason::NonEmptySourceDir,
                        });
                        return false;
                    }
                }
                if run.is_cancelled() {
                    run.report.cancelled = true;
                    record_created_dir(run, &mut dst_dir_stream_handles);
                    return false;
                }
                // Mark source folder delete-pending first (blocking new children and new folder
                // streams), then re-verify streams through the held handle before committing.
                if let Err(e) = set_delete_pending_classic(&src_dir_h, true) {
                    let reason = if e.code() == ERROR_DIR_NOT_EMPTY {
                        PartialMoveReason::NonEmptySourceDir
                    } else {
                        PartialMoveReason::SourceDeleteFailed(e.code())
                    };
                    run.report.partial_moves.push(PartialMoveItem {
                        src: src_full.to_lossy_utf8(),
                        dst: dst_sub_path.to_lossy_utf8(),
                        reason,
                    });
                    return false;
                }
                #[cfg(any(test, feature = "test-hooks"))]
                if let Some(ref hook) = run.options.hooks.after_delete_mark_before_recheck {
                    hook(&src_full.display_utf16());
                }
                let post_mark_streams = verify_src_dir_streams(run);
                if run.is_cancelled() || post_mark_streams != Ok(true) {
                    if let Err(ce) = clear_delete_mark(&src_dir_h, src_full, run) {
                        report_uncertain_source(run, src_full, &dst_sub_path, ce.code());
                    } else if run.is_cancelled() {
                        run.report.cancelled = true;
                        record_created_dir(run, &mut dst_dir_stream_handles);
                    } else {
                        let reason = if post_mark_streams.is_err() {
                            PartialMoveReason::StreamListUnavailable
                        } else {
                            PartialMoveReason::StreamSetChanged
                        };
                        run.report.partial_moves.push(PartialMoveItem {
                            src: src_full.to_lossy_utf8(),
                            dst: dst_sub_path.to_lossy_utf8(),
                            reason,
                        });
                        record_created_dir(run, &mut dst_dir_stream_handles);
                    }
                    return false;
                }
                // Keep `named_dir_src_streams` and `dst_dir_stream_handles` open until source dir
                // is marked for POSIX delete!
                match delete_by_handle_posix(&src_dir_h) {
                    Ok(()) => {
                        drop(named_dir_src_streams);
                        drop(src_dir_h);
                        drop(dst_dir_stream_handles);
                        run.items_done += 1;
                        run.report.succeeded += 1;
                        true
                    }
                    Err(e) => {
                        if let Err(ce) = clear_delete_mark(&src_dir_h, src_full, run) {
                            report_uncertain_source(run, src_full, &dst_sub_path, ce.code());
                            return false;
                        }
                        let reason = if e.code() == ERROR_DIR_NOT_EMPTY {
                            PartialMoveReason::NonEmptySourceDir
                        } else {
                            PartialMoveReason::SourceDeleteFailed(e.code())
                        };
                        run.report.partial_moves.push(PartialMoveItem {
                            src: src_full.to_lossy_utf8(),
                            dst: dst_sub_path.to_lossy_utf8(),
                            reason,
                        });
                        false
                    }
                }
            }
            Ok(_) => {
                // A file appeared in the source folder during the move -> keep folder & report!
                run.report.partial_moves.push(PartialMoveItem {
                    src: src_full.to_lossy_utf8(),
                    dst: dst_sub_path.to_lossy_utf8(),
                    reason: PartialMoveReason::NonEmptySourceDir,
                });
                false
            }
            Err(e) => {
                run.report.partial_moves.push(PartialMoveItem {
                    src: src_full.to_lossy_utf8(),
                    dst: dst_sub_path.to_lossy_utf8(),
                    reason: PartialMoveReason::SourceDeleteFailed(e.code()),
                });
                false
            }
        }
    } else {
        drop(named_dir_src_streams);
        drop(dst_dir_stream_handles);
        if !dir_stream_collision {
            run.items_done += 1;
            run.report.succeeded += 1;
        }
        all_ok && !dir_stream_collision
    }
}

#[allow(clippy::too_many_arguments)]
fn transfer_junction<C: FileOpCallbacks>(
    src_h: &WinHandle,
    src_tag: AttributeTagInfo,
    src_name: &[u16],
    src_full: &WidePath,
    dst_parent_h: &WinHandle,
    dst_parent_path: &WidePath,
    is_move: bool,
    run: &mut OpRun<'_, C>,
) -> bool {
    let reparse_buf = match get_reparse_point_raw(src_h) {
        Ok(b) => b,
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: src_full.to_lossy_utf8(),
                op: "read_junction",
                code: e.code(),
            });
            return false;
        }
    };

    let (target_name, _replace, _ignore_ro) = match resolve_dest_conflict(
        src_h,
        src_name,
        src_full,
        false,
        dst_parent_h,
        dst_parent_path,
        run,
    ) {
        Some(v) => v,
        None => return false,
    };
    if run.is_cancelled() {
        run.report.cancelled = true;
        return false;
    }

    // Create junction exclusively relative to verified destination parent handle with
    // `ShareMode::ReadOnly` so the destination stays pinned against writes/deletes/renames across
    // any read-only approval dialog and source deletion!
    let dst_junc_h = match create_relative_dir_exclusive(
        dst_parent_h,
        &target_name,
        OpenAccess::ReparseWriteDelete,
        ShareMode::ReadOnly,
    ) {
        Ok(h) => h,
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
                op: "create_junction",
                code: e.code(),
            });
            return false;
        }
    };

    if let Err(e) = set_reparse_point_raw(&dst_junc_h, &reparse_buf) {
        let _ = delete_by_handle_posix(&dst_junc_h);
        run.report.failed.push(FailedItem {
            path: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
            op: "set_junction",
            code: e.code(),
        });
        return false;
    }
    let dst_junc_id = query_file_identity(&dst_junc_h).ok();
    let dst_junc_basic = query_basic_info(&dst_junc_h).ok();

    if is_move {
        if run.is_cancelled() {
            run.report.cancelled = true;
            return false;
        }
        if src_tag.is_readonly() {
            match run.ask_readonly(&src_full.display_utf16(), true) {
                Some(true) => {
                    if run.is_cancelled() {
                        run.report.cancelled = true;
                        return false;
                    }
                    if let Err(e) = clear_readonly_on_handle(src_h, src_tag.attrs) {
                        run.report.partial_moves.push(PartialMoveItem {
                            src: src_full.to_lossy_utf8(),
                            dst: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
                            reason: PartialMoveReason::SourceDeleteFailed(e.code()),
                        });
                        return false;
                    }
                }
                Some(false) => {
                    run.report.partial_moves.push(PartialMoveItem {
                        src: src_full.to_lossy_utf8(),
                        dst: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
                        reason: PartialMoveReason::ReadOnlyDeclined,
                    });
                    return false;
                }
                None => return false,
            }
        }
        if run.is_cancelled() {
            run.report.cancelled = true;
            return false;
        }
        // Re-verify pinned destination junction handle stayed unchanged before deleting source.
        let dst_ok = dst_junc_id.is_some_and(|exp_id| {
            query_file_identity(&dst_junc_h).ok().is_some_and(|cur| {
                cur.volume_serial == exp_id.volume_serial && cur.file_id == exp_id.file_id
            })
        }) && dst_junc_basic.is_some_and(|exp_b| {
            query_basic_info(&dst_junc_h).ok().is_some_and(|cur_b| {
                exp_b.change_time == 0 || cur_b.change_time == exp_b.change_time
            })
        }) && get_reparse_point_raw(&dst_junc_h).ok().as_deref()
            == Some(reparse_buf.as_slice());
        if !dst_ok {
            run.report.partial_moves.push(PartialMoveItem {
                src: src_full.to_lossy_utf8(),
                dst: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
                reason: PartialMoveReason::DestinationChanged,
            });
            return false;
        }
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(ref hook) = run.options.hooks.after_link_dest_check {
            hook(&src_full.display_utf16());
        }
        // Re-read cancellation AFTER the blocking destination checks.
        if run.is_cancelled() {
            run.report.cancelled = true;
            return false;
        }
        if let Err(e) = delete_by_handle_posix(src_h) {
            run.report.partial_moves.push(PartialMoveItem {
                src: src_full.to_lossy_utf8(),
                dst: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
                reason: PartialMoveReason::SourceDeleteFailed(e.code()),
            });
            return false;
        }
    }
    drop(dst_junc_h);

    run.items_done += 1;
    run.report.succeeded += 1;
    true
}

#[allow(clippy::too_many_arguments)]
fn transfer_symlink<C: FileOpCallbacks>(
    src_h: &WinHandle,
    src_tag: AttributeTagInfo,
    src_name: &[u16],
    src_full: &WidePath,
    dst_parent_h: &WinHandle,
    dst_parent_path: &WidePath,
    is_move: bool,
    run: &mut OpRun<'_, C>,
) -> bool {
    let reparse_buf = match get_reparse_point_raw(src_h) {
        Ok(b) => b,
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: src_full.to_lossy_utf8(),
                op: "read_symlink",
                code: e.code(),
            });
            return false;
        }
    };
    if let Err(e) = parse_symlink_reparse_data(&reparse_buf) {
        run.report.failed.push(FailedItem {
            path: src_full.to_lossy_utf8(),
            op: "parse_symlink",
            code: e.code(),
        });
        return false;
    }

    let (target_name, replace, ignore_ro) = match resolve_dest_conflict(
        src_h,
        src_name,
        src_full,
        false,
        dst_parent_h,
        dst_parent_path,
        run,
    ) {
        Some(v) => v,
        None => return false,
    };
    if run.is_cancelled() {
        run.report.cancelled = true;
        return false;
    }

    // Create the temporary symlink strictly through an exclusive handle (`FILE_CREATE` +
    // `FSCTL_SET_REPARSE_POINT`). If `SeCreateSymbolicLinkPrivilege` is unavailable
    // (`ERROR_PRIVILEGE_NOT_HELD`), skip cleanly rather than taking ownership of an unverified
    // link reopened by name from `CreateSymbolicLinkW`.
    let tmp_name = run.next_temp_name();
    let exclusive_tmp = if src_tag.is_dir() {
        create_relative_dir_exclusive(
            dst_parent_h,
            &tmp_name,
            OpenAccess::ReparseWriteDelete,
            ShareMode::ReadOnly,
        )
    } else {
        create_relative_file_exclusive(
            dst_parent_h,
            &tmp_name,
            OpenAccess::ReparseWriteDelete,
            ShareMode::ReadOnly,
            false,
        )
    };

    let mut tmp_guard = match exclusive_tmp {
        Ok(h) => {
            let guard = TempDestFile::new(h);
            #[cfg(any(test, feature = "test-hooks"))]
            let set_res = if let Some(ref hook) = run.options.hooks.inject_symlink_privilege_denied
                && let Some(code) = hook(&src_full.display_utf16())
            {
                Err(WinError(code))
            } else {
                set_reparse_point_raw(guard.handle(), &reparse_buf)
            };
            #[cfg(not(any(test, feature = "test-hooks")))]
            let set_res = set_reparse_point_raw(guard.handle(), &reparse_buf);

            match set_res {
                Ok(()) => guard,
                Err(e) if e.code() == ERROR_PRIVILEGE_NOT_HELD => {
                    // `guard` deletes our own exclusive empty temp file on drop; never fall back
                    // to owning a path-reopened symlink without a creation-time File ID.
                    drop(guard);
                    run.report.skipped.push(SkippedItem {
                        path: src_full.to_lossy_utf8(),
                        reason: SkipReason::SymlinkPrivilegeDenied,
                    });
                    return false;
                }
                Err(e) => {
                    run.report.failed.push(FailedItem {
                        path: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
                        op: "create_symlink",
                        code: e.code(),
                    });
                    return false;
                }
            }
        }
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
                op: "create_symlink",
                code: e.code(),
            });
            return false;
        }
    };
    if run.is_cancelled() {
        run.report.cancelled = true;
        return false;
    }
    if let Err(e) = rename_by_handle_relative(
        tmp_guard.handle(),
        dst_parent_h,
        &target_name,
        replace,
        ignore_ro,
    ) {
        run.report.failed.push(FailedItem {
            path: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
            op: "place_symlink",
            code: e.code(),
        });
        return false;
    }
    // Keep `tmp_guard` OPEN (`ShareMode::ReadOnly`) across any read-only source approval dialog
    // and source deletion so the committed destination link cannot be modified or replaced!
    tmp_guard.mark_committed();
    let dst_sym_id = query_file_identity(tmp_guard.handle()).ok();
    let dst_sym_basic = query_basic_info(tmp_guard.handle()).ok();

    if is_move {
        if run.is_cancelled() {
            run.report.cancelled = true;
            return false;
        }
        if src_tag.is_readonly() {
            match run.ask_readonly(&src_full.display_utf16(), true) {
                Some(true) => {
                    if run.is_cancelled() {
                        run.report.cancelled = true;
                        return false;
                    }
                    if let Err(e) = clear_readonly_on_handle(src_h, src_tag.attrs) {
                        run.report.partial_moves.push(PartialMoveItem {
                            src: src_full.to_lossy_utf8(),
                            dst: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
                            reason: PartialMoveReason::SourceDeleteFailed(e.code()),
                        });
                        return false;
                    }
                }
                Some(false) => {
                    run.report.partial_moves.push(PartialMoveItem {
                        src: src_full.to_lossy_utf8(),
                        dst: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
                        reason: PartialMoveReason::ReadOnlyDeclined,
                    });
                    return false;
                }
                None => return false,
            }
        }
        if run.is_cancelled() {
            run.report.cancelled = true;
            return false;
        }
        // Re-verify the pinned destination symlink handle stayed unchanged before deleting source.
        let dst_ok = dst_sym_id.is_some_and(|exp_id| {
            query_file_identity(tmp_guard.handle())
                .ok()
                .is_some_and(|cur| {
                    cur.volume_serial == exp_id.volume_serial && cur.file_id == exp_id.file_id
                })
        }) && dst_sym_basic.is_some_and(|exp_b| {
            query_basic_info(tmp_guard.handle())
                .ok()
                .is_some_and(|cur_b| {
                    exp_b.change_time == 0 || cur_b.change_time == exp_b.change_time
                })
        }) && query_attribute_tag(tmp_guard.handle())
            .ok()
            .is_some_and(|t| {
                t.reparse_kind() == ReparseKind::Symlink && t.is_dir() == src_tag.is_dir()
            })
            && get_reparse_point_raw(tmp_guard.handle()).ok().as_deref()
                == Some(reparse_buf.as_slice());
        if !dst_ok {
            run.report.partial_moves.push(PartialMoveItem {
                src: src_full.to_lossy_utf8(),
                dst: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
                reason: PartialMoveReason::DestinationChanged,
            });
            return false;
        }
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(ref hook) = run.options.hooks.after_link_dest_check {
            hook(&src_full.display_utf16());
        }
        // Re-read cancellation AFTER the blocking destination checks.
        if run.is_cancelled() {
            run.report.cancelled = true;
            return false;
        }
        if let Err(e) = delete_by_handle_posix(src_h) {
            run.report.partial_moves.push(PartialMoveItem {
                src: src_full.to_lossy_utf8(),
                dst: dst_parent_path.join_child(&target_name).to_lossy_utf8(),
                reason: PartialMoveReason::SourceDeleteFailed(e.code()),
            });
            return false;
        }
    }
    drop(tmp_guard);

    run.items_done += 1;
    run.report.succeeded += 1;
    true
}

/// Resolves destination name conflicts for a file or link; returns `(final_name, replace, ignore_ro)`.
fn resolve_dest_conflict<C: FileOpCallbacks>(
    src_h: &WinHandle,
    src_name: &[u16],
    src_full: &WidePath,
    src_is_dir: bool,
    dst_parent_h: &WinHandle,
    dst_parent_path: &WidePath,
    run: &mut OpRun<'_, C>,
) -> Option<(Vec<u16>, bool, bool)> {
    let existing = open_relative_existing(
        dst_parent_h,
        src_name,
        OpenAccess::ReparseRead,
        ShareMode::All,
        false,
    );
    let Ok(existing_h) = existing else {
        return Some((src_name.to_vec(), false, false));
    };

    let src_id = query_file_identity(src_h).ok();
    let existing_id = query_file_identity(&existing_h).ok();
    let existing_tag = query_attribute_tag(&existing_h).ok();
    let dst_is_dir =
        existing_tag.is_some_and(|t| t.is_dir() && !t.reparse_kind().is_name_surrogate());
    let dst_display = dst_parent_path.join_child(src_name).display_utf16();

    match run.ask_conflict(src_name, &dst_display, src_is_dir, dst_is_dir) {
        ConflictChoice::Cancel => None,
        ConflictChoice::Skip => {
            run.report.skipped.push(SkippedItem {
                path: src_full.to_lossy_utf8(),
                reason: SkipReason::UserSkipped,
            });
            None
        }
        ConflictChoice::Rename => {
            drop(existing_h);
            for n in 2..=10_000u32 {
                let cand = numbered_rename_candidate(src_name, src_is_dir, n);
                if open_relative_existing(
                    dst_parent_h,
                    &cand,
                    OpenAccess::ReparseRead,
                    ShareMode::All,
                    false,
                )
                .is_err()
                {
                    return Some((cand, false, false));
                }
            }
            run.report.failed.push(FailedItem {
                path: dst_parent_path.join_child(src_name).to_lossy_utf8(),
                op: "conflict_rename",
                code: ERROR_ALREADY_EXISTS,
            });
            None
        }
        ConflictChoice::Overwrite => {
            if let (Some(sid), Some(eid)) = (src_id, existing_id)
                && sid.volume_serial == eid.volume_serial
                && sid.file_id == eid.file_id
            {
                run.report.skipped.push(SkippedItem {
                    path: src_full.to_lossy_utf8(),
                    reason: SkipReason::SameFile,
                });
                return None;
            }
            if dst_is_dir {
                run.report.skipped.push(SkippedItem {
                    path: src_full.to_lossy_utf8(),
                    reason: SkipReason::TargetIsDirectory,
                });
                return None;
            }
            let mut ignore_ro = false;
            if existing_tag.is_some_and(|t| t.is_readonly()) {
                match run.ask_readonly(&dst_display, false) {
                    Some(true) => ignore_ro = true,
                    Some(false) => {
                        run.report.skipped.push(SkippedItem {
                            path: src_full.to_lossy_utf8(),
                            reason: SkipReason::ReadOnlyDeclined,
                        });
                        return None;
                    }
                    None => return None,
                }
            }
            Some((src_name.to_vec(), true, ignore_ro))
        }
    }
}

/// Copies or cross-volume-moves a single regular file through verified parent handles, temp file,
/// `FileRenameInformationEx`, and (for move) steps 1–4 stream-set verification (§3).
#[allow(clippy::too_many_arguments)]
fn transfer_regular_file<C: FileOpCallbacks>(
    src_parent_h: &WinHandle,
    src_name: &[u16],
    src_full: &WidePath,
    dst_parent_h: &WinHandle,
    dst_parent_path: &WidePath,
    is_move: bool,
    expected_file_id: Option<i64>,
    expected_full_id: Option<(u64, [u8; 16])>,
    run: &mut OpRun<'_, C>,
) -> bool {
    // Step 1: Open source file relative to verified parent.
    // For move: `FILE_READ_DATA | DELETE` and `FILE_SHARE_READ` only (§3 line 457).
    let src_access = if is_move {
        OpenAccess::FileMoveSource
    } else {
        OpenAccess::FileRead
    };
    let src_share = if is_move {
        ShareMode::ReadOnly
    } else {
        ShareMode::All
    };

    let src_h = match open_relative_existing(src_parent_h, src_name, src_access, src_share, false) {
        Ok(h) => h,
        Err(e) => {
            if is_move && (e.code() == ERROR_SHARING_VIOLATION || e.code() == ERROR_LOCK_VIOLATION)
            {
                run.report.skipped.push(SkippedItem {
                    path: src_full.to_lossy_utf8(),
                    reason: SkipReason::SourceBusy,
                });
            } else {
                run.report.failed.push(FailedItem {
                    path: src_full.to_lossy_utf8(),
                    op: if is_move {
                        "open_move_source"
                    } else {
                        "open_copy_source"
                    },
                    code: e.code(),
                });
            }
            return false;
        }
    };

    // Re-check tag, EFS, and File ID on THIS exact opened handle BEFORE creating any temp file!
    let src_tag = match query_attribute_tag(&src_h) {
        Ok(t) => t,
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: src_full.to_lossy_utf8(),
                op: "query_tag",
                code: e.code(),
            });
            return false;
        }
    };
    if src_tag.is_encrypted() {
        run.report.skipped.push(SkippedItem {
            path: src_full.to_lossy_utf8(),
            reason: SkipReason::EncryptedEfs,
        });
        return false;
    }
    if src_tag.reparse_kind().is_name_surrogate() || src_tag.is_dir() {
        run.report.skipped.push(SkippedItem {
            path: src_full.to_lossy_utf8(),
            reason: SkipReason::ParentSwappedOrIdChanged,
        });
        return false;
    }
    if let Some(exp_full) = expected_full_id {
        match query_file_identity(&src_h) {
            Ok(actual) if (actual.volume_serial, actual.file_id) == exp_full => {}
            _ => {
                run.report.skipped.push(SkippedItem {
                    path: src_full.to_lossy_utf8(),
                    reason: SkipReason::ParentSwappedOrIdChanged,
                });
                return false;
            }
        }
    }
    if let Some(exp_id) = expected_file_id
        && exp_id != 0
        && let Ok(id) = query_file_identity(&src_h)
        && id.file_index_64 != exp_id as u64
    {
        run.report.skipped.push(SkippedItem {
            path: src_full.to_lossy_utf8(),
            reason: SkipReason::ParentSwappedOrIdChanged,
        });
        return false;
    }

    let src_basic = match query_basic_info(&src_h) {
        Ok(b) => b,
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: src_full.to_lossy_utf8(),
                op: "query_basic",
                code: e.code(),
            });
            return false;
        }
    };
    let src_size = match query_file_size(&src_h) {
        Ok(s) => s,
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: src_full.to_lossy_utf8(),
                op: "query_size",
                code: e.code(),
            });
            return false;
        }
    };
    let vol_streams = query_volume_stream_support(&src_h);

    // Enumerate & lock every existing named stream on the source handle.
    // On a stream-capable volume, a stream-enumeration error MUST fail BOTH copy and move
    // rather than silently treating the stream list as empty!
    let raw_streams: Vec<StreamInfo> = match enumerate_streams_with_hook(&src_h, src_full, run) {
        Ok(list) => list,
        Err(e) => {
            if vol_streams == VolumeStreamSupport::Supported
                || (is_move && vol_streams == VolumeStreamSupport::Unknown)
            {
                run.report.failed.push(FailedItem {
                    path: src_full.to_lossy_utf8(),
                    op: "enumerate_streams",
                    code: e.code(),
                });
                return false;
            }
            Vec::new()
        }
    };

    // Open every named stream relative to `src_h` and hold all of them until deletion finishes.
    // Note: when `is_move`, `src_h` holds `DELETE` + `ShareMode::ReadOnly`, so named streams open
    // with `ShareMode::ReadDelete` (blocks all external writes on the stream while compatible with
    // our own `src_h`'s `DELETE` right).
    let stream_share = if is_move {
        ShareMode::ReadDelete
    } else {
        ShareMode::All
    };
    let mut named_src_streams: Vec<(Vec<u16>, WinHandle)> = Vec::new();
    for st in &raw_streams {
        if is_default_data_stream(&st.name) {
            continue;
        }
        match open_relative_stream_existing(&src_h, &st.name, OpenAccess::StreamRead, stream_share)
        {
            Ok(sh) => named_src_streams.push((st.name.clone(), sh)),
            Err(e) => {
                if is_move
                    && (e.code() == ERROR_SHARING_VIOLATION || e.code() == ERROR_LOCK_VIOLATION)
                {
                    // §3: named stream open for writing -> keep source intact, report not moved.
                    run.report.skipped.push(SkippedItem {
                        path: src_full.to_lossy_utf8(),
                        reason: SkipReason::SourceBusy,
                    });
                    return false;
                }
                run.report.failed.push(FailedItem {
                    path: src_full.to_lossy_utf8(),
                    op: "open_source_stream",
                    code: e.code(),
                });
                return false;
            }
        }
    }

    // Resolve destination conflict BEFORE creating the temp file (so Skip/Cancel creates nothing).
    let (mut final_name, replace, ignore_ro) = match resolve_dest_conflict(
        &src_h,
        src_name,
        src_full,
        false,
        dst_parent_h,
        dst_parent_path,
        run,
    ) {
        Some(v) => v,
        None => return false,
    };

    // Re-check cancel right before creating temp file.
    if run.is_cancelled() {
        run.report.cancelled = true;
        return false;
    }

    let use_unbuffered = src_size >= run.options.unbuffered_threshold_bytes
        && run.options.unbuffered_threshold_bytes > 0
        && src_size > 0;

    // Create exclusive temp file with `ShareMode::ReadOnly` (denies all external writes,
    // renames, and deletes from creation all the way through source deletion!).
    let mut temp_guard = match create_unique_temp_file(dst_parent_h, use_unbuffered, run) {
        Ok(g) => g,
        Err(e) => {
            run.report.failed.push(FailedItem {
                path: dst_parent_path.join_child(&final_name).to_lossy_utf8(),
                op: "create_temp",
                code: e.code(),
            });
            return false;
        }
    };

    // Step 2: Copy main stream and every opened named stream into the temp file, recording the
    // exact manifest of streams actually written and keeping destination stream handles open
    // (write-denied) until after source deletion finishes.
    let copied_main = match copy_stream_data(
        &src_h,
        temp_guard.handle(),
        src_size,
        use_unbuffered,
        src_full,
        true,
        run,
    ) {
        Ok(n) => n,
        Err(CopyStreamErr::Cancelled) => return false,
        Err(CopyStreamErr::Io(code)) => {
            run.report.failed.push(FailedItem {
                path: src_full.to_lossy_utf8(),
                op: "copy_data",
                code,
            });
            return false;
        }
    };

    let mut written_entries = vec![StreamManifestEntry::new(
        &"::$DATA".encode_utf16().collect::<Vec<_>>(),
        copied_main,
    )];
    let mut dst_stream_handles: Vec<(Vec<u16>, WinHandle)> = Vec::new();

    for (st_name, st_src_h) in &named_src_streams {
        if run.is_cancelled() {
            run.report.cancelled = true;
            return false;
        }
        // Deny external write sharing on destination named streams too (`ReadDelete`
        // blocks all external writes while remaining compatible with `temp_guard`'s `DELETE` right).
        let st_dst_h = match create_relative_stream_exclusive(
            temp_guard.handle(),
            st_name,
            OpenAccess::StreamWrite,
            ShareMode::ReadDelete,
        ) {
            Ok(h) => h,
            Err(e) => {
                // Destination volume may not support ADS (e.g. FAT32): for cross-volume move,
                // step 4 compares written manifest and preserves source as a partial move.
                if is_move
                    && (e.code() == ERROR_INVALID_PARAMETER
                        || e.code() == ERROR_NOT_SUPPORTED
                        || e.code() == ERROR_INVALID_FUNCTION)
                {
                    continue;
                }
                run.report.failed.push(FailedItem {
                    path: dst_parent_path.join_child(&final_name).to_lossy_utf8(),
                    op: "create_dest_stream",
                    code: e.code(),
                });
                return false;
            }
        };
        let st_size = query_file_size(st_src_h).unwrap_or(0);
        match copy_stream_data(st_src_h, &st_dst_h, st_size, false, src_full, false, run) {
            Ok(n) => {
                // Flush each destination stream and treat flush error as failure.
                if let Err(fe) = flush_handle_with_hook(&st_dst_h, src_full, run) {
                    run.report.failed.push(FailedItem {
                        path: dst_parent_path.join_child(&final_name).to_lossy_utf8(),
                        op: "flush_dest_stream",
                        code: fe.code(),
                    });
                    return false;
                }
                written_entries.push(StreamManifestEntry::new(st_name, n));
                dst_stream_handles.push((st_name.clone(), st_dst_h));
            }
            Err(CopyStreamErr::Cancelled) => return false,
            Err(CopyStreamErr::Io(code)) => {
                run.report.failed.push(FailedItem {
                    path: src_full.to_lossy_utf8(),
                    op: "copy_stream",
                    code,
                });
                return false;
            }
        }
    }

    // Flush the main destination stream BEFORE verification & publish; a flush failure
    // MUST abort the copy/move (deleting the temp file and keeping the source intact) because a
    // cached re-read after a failed flush does not prove the copy reached durable storage.
    if let Err(fe) = flush_handle_with_hook(temp_guard.handle(), src_full, run) {
        run.report.failed.push(FailedItem {
            path: dst_parent_path.join_child(&final_name).to_lossy_utf8(),
            op: "flush_dest",
            code: fe.code(),
        });
        return false;
    }

    let written_manifest = WrittenStreamManifest::new(copied_main, written_entries);

    // Step 3 (cross-volume move): verify size of every stream, re-read through destination handles,
    // and compare byte-for-byte with our locked source handles BEFORE moving temp file into place,
    // capturing SHA-256 hashes of every verified stream at zero extra disk I/O.
    let verified_hashes = if is_move {
        match verify_written_temp_file(
            &src_h,
            &named_src_streams,
            temp_guard.handle(),
            &dst_stream_handles,
            &written_manifest,
            use_unbuffered,
            &run.cancel,
        ) {
            Ok(hashes) => {
                #[cfg(any(test, feature = "test-hooks"))]
                if let Some(ref hook) = run.options.hooks.after_verify_before_rename {
                    hook(&src_full.display_utf16());
                }
                Some(hashes)
            }
            Err(err) => {
                match err {
                    CopyStreamErr::Cancelled => {
                        run.report.cancelled = true;
                    }
                    CopyStreamErr::Io(code) => {
                        run.report.failed.push(FailedItem {
                            path: src_full.to_lossy_utf8(),
                            op: "verify_dest",
                            code,
                        });
                    }
                }
                return false;
            }
        }
    } else {
        None
    };

    // Copy timestamps and safe attributes onto the temp file before renaming it into place.
    let mut dst_attrs = src_basic.attrs & COPYABLE_FILE_ATTRS;
    if dst_attrs == 0 {
        dst_attrs = 0x80; // FILE_ATTRIBUTE_NORMAL
    }
    if let Err(e) = set_basic_info(
        temp_guard.handle(),
        &BasicFileInfo {
            creation_time: src_basic.creation_time,
            last_access_time: src_basic.last_access_time,
            last_write_time: src_basic.last_write_time,
            change_time: 0,
            attrs: dst_attrs,
        },
    ) {
        log::debug!("set_basic_info on temp file returned {e}");
    }
    if let Err(fe) = flush_handle_with_hook(temp_guard.handle(), src_full, run) {
        run.report.failed.push(FailedItem {
            path: dst_parent_path.join_child(&final_name).to_lossy_utf8(),
            op: "flush_dest",
            code: fe.code(),
        });
        return false;
    }

    if run.is_cancelled() {
        run.report.cancelled = true;
        return false;
    }

    // Atomically move temp file into place (`FileRenameInformationEx` relative to verified dst parent)
    // while `temp_guard` (`ShareMode::ReadOnly`) and `dst_stream_handles` (`ShareMode::ReadDelete`)
    // stay open!
    let mut placed = false;
    if !replace && final_name != src_name {
        // Rename conflict mode: retry next numbered suffix if another process raced on `final_name`.
        for extra in 0..1000u32 {
            let cand = if extra == 0 {
                final_name.clone()
            } else {
                numbered_rename_candidate(src_name, false, extra + 2)
            };
            match rename_by_handle_relative(temp_guard.handle(), dst_parent_h, &cand, false, false)
            {
                Ok(()) => {
                    final_name = cand;
                    placed = true;
                    break;
                }
                Err(e) if e.code() == ERROR_ALREADY_EXISTS || e.code() == ERROR_FILE_EXISTS => {
                    continue;
                }
                Err(e) => {
                    run.report.failed.push(FailedItem {
                        path: dst_parent_path.join_child(&cand).to_lossy_utf8(),
                        op: "place_dest",
                        code: e.code(),
                    });
                    return false;
                }
            }
        }
    } else {
        match rename_by_handle_relative(
            temp_guard.handle(),
            dst_parent_h,
            &final_name,
            replace,
            ignore_ro,
        ) {
            Ok(()) => placed = true,
            Err(e) => {
                if e.code() == ERROR_ACCESS_DENIED && replace && !ignore_ro {
                    run.report.skipped.push(SkippedItem {
                        path: dst_parent_path.join_child(&final_name).to_lossy_utf8(),
                        reason: SkipReason::ReadOnlyDeclined,
                    });
                } else if e.code() == ERROR_INVALID_PARAMETER || e.code() == ERROR_NOT_SUPPORTED {
                    run.report.skipped.push(SkippedItem {
                        path: dst_parent_path.join_child(&final_name).to_lossy_utf8(),
                        reason: SkipReason::ReplaceNotSupported,
                    });
                } else {
                    run.report.failed.push(FailedItem {
                        path: dst_parent_path.join_child(&final_name).to_lossy_utf8(),
                        op: "place_dest",
                        code: e.code(),
                    });
                }
                return false;
            }
        }
    }

    if !placed {
        return false;
    }
    // Mark committed so `TempDestFile::drop` will NOT delete the published file, while STILL
    // keeping `temp_guard` and `dst_stream_handles` open (pinning the destination against writes,
    // renames, and deletes) until AFTER source deletion finishes.
    temp_guard.mark_committed();

    let dst_full = dst_parent_path.join_child(&final_name);

    if !is_move {
        drop(dst_stream_handles);
        drop(temp_guard);
        run.items_done += 1;
        run.report.succeeded += 1;
        return true;
    }

    // Snapshot committed destination identity & metadata straight from the held handles (for both
    // safe post-cancel cleanup records and post-dialog destination verification).
    let dst_parent_id = query_file_identity(dst_parent_h).ok();
    let dst_item_id = query_file_identity(temp_guard.handle()).ok();
    let dst_committed_basic = query_basic_info(temp_guard.handle()).ok();
    let dst_committed_size = query_file_size(temp_guard.handle()).unwrap_or(copied_main);
    let dst_vol_streams = query_volume_stream_support(temp_guard.handle());
    let dst_committed_streams = if dst_vol_streams == VolumeStreamSupport::Supported {
        enumerate_streams(temp_guard.handle()).ok().map(|list| {
            let mut v: Vec<StreamManifestEntry> = list
                .into_iter()
                .map(|s| StreamManifestEntry::new(&s.name, s.size))
                .collect();
            v.sort();
            v
        })
    } else {
        None
    };

    let build_created_file_record =
        |dst_streams: &mut Vec<(Vec<u16>, WinHandle)>| -> Option<CreatedDestRecord> {
            // Close destination stream handles first while `temp_guard` stays held read-only so we
            // snapshot the exact post-cleanup `ChangeTime` / `LastWriteTime` of the committed file.
            dst_streams.clear();
            if replace {
                return None;
            }
            let pid = dst_parent_id?;
            let iid = dst_item_id?;
            let (main_sha256, named_hashes) = verified_hashes.as_ref()?;
            let basic = query_basic_info(temp_guard.handle())
                .ok()
                .or(dst_committed_basic)?;
            let sz = query_file_size(temp_guard.handle()).unwrap_or(dst_committed_size);
            let expected_streams = match dst_vol_streams {
                VolumeStreamSupport::Unsupported => ExpectedStreams::UnsupportedVolume,
                VolumeStreamSupport::Supported => {
                    // Require stream enumeration to succeed and match our verified hashes; never
                    // emit a cleanup record with an unchecked stream list!
                    let list = enumerate_streams(temp_guard.handle()).ok()?;
                    let mut cur_named: Vec<StreamManifestEntry> = list
                        .into_iter()
                        .filter(|s| !is_default_data_stream(&s.name))
                        .map(|s| StreamManifestEntry::new(&s.name, s.size))
                        .collect();
                    cur_named.sort();
                    let exp_named: Vec<StreamManifestEntry> = named_hashes
                        .iter()
                        .map(|h| StreamManifestEntry {
                            name_lower: h.name_lower.clone(),
                            size: h.size,
                        })
                        .collect();
                    if cur_named != exp_named {
                        return None;
                    }
                    ExpectedStreams::Verified(named_hashes.clone())
                }
                VolumeStreamSupport::Unknown => return None,
            };
            Some(CreatedDestRecord {
                parent: dst_parent_path.clone(),
                parent_identity: (pid.volume_serial, pid.file_id),
                leaf_name: final_name.clone(),
                item_identity: (iid.volume_serial, iid.file_id),
                is_dir: false,
                expected_size: sz,
                expected_change_time: basic.change_time,
                expected_last_write_time: basic.last_write_time,
                expected_main_sha256: Some(*main_sha256),
                expected_streams,
                expected_was_readonly: (basic.attrs & FILE_ATTRIBUTE_READONLY) != 0,
            })
        };

    // Step 4 (cross-volume move): run the normal stream/`ChangeTime` pre-check first, mark the
    // held source handle delete-pending (blocking new opens and new named streams), then
    // re-enumerate streams through the held handle and commit only on an exact match against the
    // verified destination manifest (otherwise clear the mark checking any error and keep source).
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = run.options.hooks.after_verify_before_delete {
        hook(&src_full.display_utf16());
    }

    let before_snap = SourceSnapshotBefore {
        main_size: src_size,
        change_time: src_basic.change_time,
        last_write_time: src_basic.last_write_time,
        volume_streams: vol_streams,
    };

    let record_partial = |run: &mut OpRun<'_, C>,
                          dst_streams: &mut Vec<(Vec<u16>, WinHandle)>,
                          reason: PartialMoveReason| {
        run.report.partial_moves.push(PartialMoveItem {
            src: src_full.to_lossy_utf8(),
            dst: dst_full.to_lossy_utf8(),
            reason,
        });
        if let Some(rec) = build_created_file_record(dst_streams) {
            run.report.unmoved_created_copies.push(rec);
        }
    };

    if run.is_cancelled() {
        run.report.cancelled = true;
        if let Some(rec) = build_created_file_record(&mut dst_stream_handles) {
            run.report.unmoved_created_copies.push(rec);
        }
        return false;
    }

    // Confirmation #1 (before any read-only prompt or attribute change).
    let after1 = match read_source_snapshot_after(&src_h, src_full, run) {
        Ok(s) => s,
        Err(_) => {
            record_partial(
                run,
                &mut dst_stream_handles,
                PartialMoveReason::StreamListUnavailable,
            );
            return false;
        }
    };
    if let Step4Decision::KeepSource(reason) =
        decide_source_delete(&before_snap, &written_manifest, &after1)
    {
        record_partial(run, &mut dst_stream_handles, reason);
        return false;
    }

    // Handle read-only source file: clear ONLY with explicit user approval, while keeping both
    // source handles and destination handles pinned!
    let mut check_before = before_snap;
    if src_tag.is_readonly() {
        match run.ask_readonly(&src_full.display_utf16(), true) {
            Some(true) => {
                if run.is_cancelled() {
                    run.report.cancelled = true;
                    if let Some(rec) = build_created_file_record(&mut dst_stream_handles) {
                        run.report.unmoved_created_copies.push(rec);
                    }
                    return false;
                }
                // Re-check source streams BEFORE clearing read-only so we never clear read-only
                // on a file that changed while the approval dialog was open.
                let pre_clear = match read_source_snapshot_after(&src_h, src_full, run) {
                    Ok(s) => s,
                    Err(_) => {
                        record_partial(
                            run,
                            &mut dst_stream_handles,
                            PartialMoveReason::StreamListUnavailable,
                        );
                        return false;
                    }
                };
                if let Step4Decision::KeepSource(reason) =
                    decide_source_delete(&before_snap, &written_manifest, &pre_clear)
                {
                    record_partial(run, &mut dst_stream_handles, reason);
                    return false;
                }
                if run.is_cancelled() {
                    run.report.cancelled = true;
                    if let Some(rec) = build_created_file_record(&mut dst_stream_handles) {
                        run.report.unmoved_created_copies.push(rec);
                    }
                    return false;
                }
                if let Err(e) = clear_readonly_on_handle(&src_h, src_tag.attrs) {
                    record_partial(
                        run,
                        &mut dst_stream_handles,
                        PartialMoveReason::SourceDeleteFailed(e.code()),
                    );
                    return false;
                }
                match query_basic_info(&src_h) {
                    Ok(refreshed) => {
                        check_before.change_time = refreshed.change_time;
                    }
                    Err(_) => {
                        record_partial(
                            run,
                            &mut dst_stream_handles,
                            PartialMoveReason::ChangeTimeUnavailable,
                        );
                        return false;
                    }
                }
            }
            Some(false) => {
                record_partial(
                    run,
                    &mut dst_stream_handles,
                    PartialMoveReason::ReadOnlyDeclined,
                );
                return false;
            }
            None => {
                if let Some(rec) = build_created_file_record(&mut dst_stream_handles) {
                    run.report.unmoved_created_copies.push(rec);
                }
                return false;
            }
        }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = run.options.hooks.after_first_check_before_final_check {
        hook(&src_full.display_utf16());
    }
    if run.is_cancelled() {
        run.report.cancelled = true;
        if let Some(rec) = build_created_file_record(&mut dst_stream_handles) {
            run.report.unmoved_created_copies.push(rec);
        }
        return false;
    }

    // Re-verify that the pinned destination itself was not modified (e.g. an external
    // ADS added while the approval dialog sat open) before marking source delete-pending!
    if !verify_committed_dest_unchanged(
        temp_guard.handle(),
        dst_committed_size,
        dst_committed_basic.as_ref(),
        dst_committed_streams.as_deref(),
        dst_vol_streams,
    ) {
        record_partial(
            run,
            &mut dst_stream_handles,
            PartialMoveReason::DestinationChanged,
        );
        return false;
    }

    // Step 4a: Final pre-mark stream/`ChangeTime` check BEFORE setting delete-pending.
    let after_pre_mark = match read_source_snapshot_after(&src_h, src_full, run) {
        Ok(s) => s,
        Err(_) => {
            record_partial(
                run,
                &mut dst_stream_handles,
                PartialMoveReason::StreamListUnavailable,
            );
            return false;
        }
    };
    if let Step4Decision::KeepSource(reason) =
        decide_source_delete(&check_before, &written_manifest, &after_pre_mark)
    {
        record_partial(run, &mut dst_stream_handles, reason);
        return false;
    }

    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = run.options.hooks.after_final_precheck_before_delete_mark {
        hook(&src_full.display_utf16());
    }
    if run.is_cancelled() {
        run.report.cancelled = true;
        if let Some(rec) = build_created_file_record(&mut dst_stream_handles) {
            run.report.unmoved_created_copies.push(rec);
        }
        return false;
    }

    // Step 4b: Mark source delete-pending on the held handle so NTFS rejects all further opens of
    // this file (including creation of any new named ADS).
    if let Err(e) = set_delete_pending_classic(&src_h, true) {
        record_partial(
            run,
            &mut dst_stream_handles,
            PartialMoveReason::SourceDeleteFailed(e.code()),
        );
        return false;
    }

    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = run.options.hooks.after_delete_mark_before_recheck {
        hook(&src_full.display_utf16());
    }

    // Step 4c: Re-enumerate streams through the held delete-pending handle and re-check the
    // destination; commit only on an exact match, otherwise clear delete-pending checking any error.
    let mut rollback_reason: Option<PartialMoveReason> = None;
    if !run.is_cancelled() {
        if !verify_committed_dest_unchanged(
            temp_guard.handle(),
            dst_committed_size,
            dst_committed_basic.as_ref(),
            dst_committed_streams.as_deref(),
            dst_vol_streams,
        ) {
            rollback_reason = Some(PartialMoveReason::DestinationChanged);
        } else {
            match read_source_snapshot_after(&src_h, src_full, run) {
                Ok(after_marked) => {
                    if let Step4Decision::KeepSource(reason) =
                        decide_source_delete(&check_before, &written_manifest, &after_marked)
                    {
                        rollback_reason = Some(reason);
                    }
                }
                Err(_) => {
                    rollback_reason = Some(PartialMoveReason::StreamListUnavailable);
                }
            }
        }
    }
    // Re-read cancellation AFTER the blocking queries above.
    let rollback_cancelled = run.is_cancelled();

    if rollback_cancelled || rollback_reason.is_some() {
        if let Err(clear_err) = clear_delete_mark(&src_h, src_full, run) {
            // The source may still be deleted when its handle closes: the destination may be the
            // only copy, so it is never offered for cleanup.
            report_uncertain_source(run, src_full, &dst_full, clear_err.code());
            return false;
        }
        if rollback_cancelled {
            run.report.cancelled = true;
            if let Some(rec) = build_created_file_record(&mut dst_stream_handles) {
                run.report.unmoved_created_copies.push(rec);
            }
        } else if let Some(reason) = rollback_reason {
            record_partial(run, &mut dst_stream_handles, reason);
        }
        return false;
    }

    // Commit POSIX unlink ONLY after post-mark enumeration matched exactly, while
    // `named_src_streams`, `temp_guard`, and `dst_stream_handles` are ALL STILL HELD OPEN!
    if let Err(e) = delete_by_handle_posix(&src_h) {
        if let Err(ce) = clear_delete_mark(&src_h, src_full, run) {
            report_uncertain_source(run, src_full, &dst_full, ce.code());
        } else {
            record_partial(
                run,
                &mut dst_stream_handles,
                PartialMoveReason::SourceDeleteFailed(e.code()),
            );
        }
        return false;
    }

    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = run.options.hooks.after_delete_request {
        hook(&src_full.display_utf16());
    }

    // Close source handles first so source unlinks immediately, then release destination pins!
    drop(named_src_streams);
    drop(src_h);
    drop(dst_stream_handles);
    drop(temp_guard);

    run.items_done += 1;
    run.report.succeeded += 1;
    true
}

/// Clears a source delete mark (`ERROR_*` injectable in tests).
fn clear_delete_mark<C: FileOpCallbacks>(
    handle: &WinHandle,
    src_full: &WidePath,
    run: &OpRun<'_, C>,
) -> Result<(), WinError> {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = run.options.hooks.inject_clear_mark_error
        && let Some(code) = hook(&src_full.display_utf16())
    {
        return Err(WinError(code));
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = (src_full, run);
    set_delete_pending_classic(handle, false)
}

fn source_dir_stream_support<C: FileOpCallbacks>(
    handle: &WinHandle,
    run: &OpRun<'_, C>,
) -> VolumeStreamSupport {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(v) = run.options.hooks.source_dir_stream_support {
        return v;
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = run;
    query_volume_stream_support(handle)
}

/// Reports a source whose delete mark could not be cleared: it may still be deleted when its
/// handle closes, so the destination copy is kept and never offered for cleanup.
fn report_uncertain_source<C: FileOpCallbacks>(
    run: &mut OpRun<'_, C>,
    src_full: &WidePath,
    dst_full: &WidePath,
    code: u32,
) {
    run.report.failed.push(FailedItem {
        path: src_full.to_lossy_utf8(),
        op: "clear_delete_pending",
        code,
    });
    run.report.partial_moves.push(PartialMoveItem {
        src: src_full.to_lossy_utf8(),
        dst: dst_full.to_lossy_utf8(),
        reason: PartialMoveReason::ClearDeleteMarkFailed(code),
    });
}

fn flush_handle_with_hook<C: FileOpCallbacks>(
    handle: &WinHandle,
    src_full: &WidePath,
    run: &OpRun<'_, C>,
) -> Result<(), WinError> {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = run.options.hooks.inject_flush_error
        && let Some(code) = hook(&src_full.display_utf16())
    {
        return Err(WinError(code));
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = (src_full, run);
    flush_handle(handle)
}

fn enumerate_streams_with_hook<C: FileOpCallbacks>(
    handle: &WinHandle,
    src_full: &WidePath,
    run: &OpRun<'_, C>,
) -> Result<Vec<StreamInfo>, WinError> {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(ref hook) = run.options.hooks.inject_stream_enum_error
        && let Some(code) = hook(&src_full.display_utf16())
    {
        return Err(WinError(code));
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = (src_full, run);
    enumerate_streams(handle)
}

fn verify_committed_dest_unchanged(
    dst_h: &WinHandle,
    expected_size: u64,
    expected_basic: Option<&BasicFileInfo>,
    expected_streams: Option<&[StreamManifestEntry]>,
    dst_vol_streams: VolumeStreamSupport,
) -> bool {
    let Some(exp_basic) = expected_basic else {
        return false;
    };
    let Ok(cur_size) = query_file_size(dst_h) else {
        return false;
    };
    if cur_size != expected_size {
        return false;
    }
    let Ok(cur_basic) = query_basic_info(dst_h) else {
        return false;
    };
    if cur_basic.last_write_time != exp_basic.last_write_time {
        return false;
    }
    if dst_vol_streams == VolumeStreamSupport::Supported {
        if exp_basic.change_time == 0 || cur_basic.change_time != exp_basic.change_time {
            return false;
        }
        let Some(exp_s) = expected_streams else {
            return false;
        };
        let Ok(cur_list) = enumerate_streams(dst_h) else {
            return false;
        };
        let mut cur_s: Vec<StreamManifestEntry> = cur_list
            .into_iter()
            .map(|s| StreamManifestEntry::new(&s.name, s.size))
            .collect();
        cur_s.sort();
        if cur_s.as_slice() != exp_s {
            return false;
        }
    }
    true
}

fn read_source_snapshot_after<C: FileOpCallbacks>(
    src_h: &WinHandle,
    src_full: &WidePath,
    run: &OpRun<'_, C>,
) -> Result<SourceSnapshotAfter, WinError> {
    let basic = query_basic_info(src_h)?;
    let main_size = query_file_size(src_h)?;
    let streams = enumerate_streams_with_hook(src_h, src_full, run)
        .ok()
        .map(|list| {
            list.into_iter()
                .map(|s| StreamManifestEntry::new(&s.name, s.size))
                .collect()
        });
    Ok(SourceSnapshotAfter {
        main_size,
        change_time: basic.change_time,
        last_write_time: basic.last_write_time,
        streams,
    })
}

fn create_unique_temp_file<C: FileOpCallbacks>(
    dst_parent_h: &WinHandle,
    unbuffered: bool,
    run: &mut OpRun<'_, C>,
) -> Result<TempDestFile, WinError> {
    for _ in 0..1_000 {
        let name = run.next_temp_name();
        // Deny ALL external write and delete sharing (`ShareMode::ReadOnly`) on the
        // exclusive temp file so nothing can modify or replace it before/after commit.
        match create_relative_file_exclusive(
            dst_parent_h,
            &name,
            OpenAccess::FileReadWriteDelete,
            ShareMode::ReadOnly,
            unbuffered,
        ) {
            Ok(h) => return Ok(TempDestFile::new(h)),
            Err(e) if e.code() == ERROR_ALREADY_EXISTS || e.code() == ERROR_FILE_EXISTS => {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Err(WinError(ERROR_ALREADY_EXISTS))
}

enum CopyStreamErr {
    Cancelled,
    Io(u32),
}

fn copy_stream_data<C: FileOpCallbacks>(
    src_h: &WinHandle,
    dst_h: &WinHandle,
    expected_size: u64,
    unbuffered: bool,
    src_full: &WidePath,
    is_main_stream: bool,
    run: &mut OpRun<'_, C>,
) -> Result<u64, CopyStreamErr> {
    let mut total_written = 0u64;
    #[cfg(any(test, feature = "test-hooks"))]
    let mut fired_during_hook = false;

    if unbuffered {
        let sector = query_sector_size(dst_h) as usize;
        let chunk_len = UNBUFFERED_CHUNK_SIZE.div_ceil(sector) * sector;
        let mut abuf =
            AlignedBuffer::new(chunk_len, sector).map_err(|e| CopyStreamErr::Io(e.code()))?;
        let slice = abuf.as_mut_slice();

        loop {
            if run.is_cancelled() {
                run.report.cancelled = true;
                return Err(CopyStreamErr::Cancelled);
            }
            let n = read_handle(src_h, slice).map_err(|e| CopyStreamErr::Io(e.code()))?;
            if n == 0 {
                break;
            }
            #[cfg(any(test, feature = "test-hooks"))]
            if is_main_stream
                && !fired_during_hook
                && let Some(ref hook) = run.options.hooks.during_copy_stream
            {
                fired_during_hook = true;
                hook(&src_full.display_utf16());
            }

            let write_len = n.div_ceil(sector) * sector;
            if write_len > n {
                slice[n..write_len].fill(0);
            }
            let mut off = 0usize;
            while off < write_len {
                let w = write_handle(dst_h, &slice[off..write_len])
                    .map_err(|e| CopyStreamErr::Io(e.code()))?;
                if w == 0 {
                    return Err(CopyStreamErr::Io(29)); // ERROR_WRITE_FAULT
                }
                off += w;
            }
            total_written += n as u64;
            run.bytes_done += n as u64;
            run.emit_progress(&src_full.leaf_name_utf16(), false);
        }
        // Trim any sector-padding zeros to exact logical EOF.
        set_end_of_file(dst_h, total_written).map_err(|e| CopyStreamErr::Io(e.code()))?;
        let _ = expected_size;
    } else {
        let mut buf = vec![0u8; BUFFERED_CHUNK_SIZE];
        loop {
            if run.is_cancelled() {
                run.report.cancelled = true;
                return Err(CopyStreamErr::Cancelled);
            }
            let n = read_handle(src_h, &mut buf).map_err(|e| CopyStreamErr::Io(e.code()))?;
            if n == 0 {
                break;
            }
            #[cfg(any(test, feature = "test-hooks"))]
            if is_main_stream
                && !fired_during_hook
                && let Some(ref hook) = run.options.hooks.during_copy_stream
            {
                fired_during_hook = true;
                hook(&src_full.display_utf16());
            }

            let mut off = 0usize;
            while off < n {
                let w =
                    write_handle(dst_h, &buf[off..n]).map_err(|e| CopyStreamErr::Io(e.code()))?;
                if w == 0 {
                    return Err(CopyStreamErr::Io(29));
                }
                off += w;
            }
            total_written += n as u64;
            run.bytes_done += n as u64;
            run.emit_progress(&src_full.leaf_name_utf16(), false);
        }
        // Fire hook even for 0-byte files so tests with empty/tiny files still trigger reliably.
        #[cfg(any(test, feature = "test-hooks"))]
        if is_main_stream
            && !fired_during_hook
            && let Some(ref hook) = run.options.hooks.during_copy_stream
        {
            hook(&src_full.display_utf16());
        }
        let _ = expected_size;
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = is_main_stream;

    Ok(total_written)
}

#[cfg(test)]
pub(crate) fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new().unwrap_or_else(|e| panic!("CNG SHA-256: {e}"));
    // Feed in uneven pieces so streaming across calls is exercised too.
    for chunk in data.chunks(37) {
        h.update(chunk)
            .unwrap_or_else(|e| panic!("CNG SHA-256: {e}"));
    }
    h.finish().unwrap_or_else(|e| panic!("CNG SHA-256: {e}"))
}

fn sha256_handle(handle: &WinHandle, cancel: &AtomicBool) -> Result<[u8; 32], CopyStreamErr> {
    seek_handle(handle, 0).map_err(|e| CopyStreamErr::Io(e.code()))?;
    let mut hasher = Sha256::new().map_err(|e| CopyStreamErr::Io(e.code()))?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(CopyStreamErr::Cancelled);
        }
        let n = read_handle(handle, &mut buf).map_err(|e| CopyStreamErr::Io(e.code()))?;
        if n == 0 {
            break;
        }
        hasher
            .update(&buf[..n])
            .map_err(|e| CopyStreamErr::Io(e.code()))?;
    }
    hasher.finish().map_err(|e| CopyStreamErr::Io(e.code()))
}

fn verify_written_temp_file(
    src_main_h: &WinHandle,
    src_named_streams: &[(Vec<u16>, WinHandle)],
    dst_main_h: &WinHandle,
    dst_named_streams: &[(Vec<u16>, WinHandle)],
    manifest: &WrittenStreamManifest,
    dst_unbuffered: bool,
    cancel: &AtomicBool,
) -> Result<([u8; 32], Vec<VerifiedStreamHash>), CopyStreamErr> {
    let dst_size = query_file_size(dst_main_h).map_err(|e| CopyStreamErr::Io(e.code()))?;
    if dst_size != manifest.main_size {
        return Err(CopyStreamErr::Io(13)); // ERROR_INVALID_DATA
    }
    let main_hash = verify_streams_equal(src_main_h, dst_main_h, dst_size, dst_unbuffered, cancel)?;

    let mut named_hashes = Vec::with_capacity(src_named_streams.len());
    for (st_name, st_src_h) in src_named_streams {
        let lower = ascii_lower_utf16(st_name);
        let Some(entry) = manifest.streams.iter().find(|e| e.name_lower == lower) else {
            continue;
        };
        let Some((_, st_dst_h)) = dst_named_streams
            .iter()
            .find(|(dn, _)| ascii_lower_utf16(dn) == lower)
        else {
            return Err(CopyStreamErr::Io(13));
        };
        let st_dst_size = query_file_size(st_dst_h).map_err(|e| CopyStreamErr::Io(e.code()))?;
        if st_dst_size != entry.size {
            return Err(CopyStreamErr::Io(13));
        }
        let h = verify_streams_equal(st_src_h, st_dst_h, st_dst_size, false, cancel)?;
        named_hashes.push(VerifiedStreamHash::new(st_name, st_dst_size, h));
    }
    named_hashes.sort();

    Ok((main_hash, named_hashes))
}

fn verify_streams_equal(
    src_h: &WinHandle,
    dst_h: &WinHandle,
    expected_len: u64,
    dst_unbuffered: bool,
    cancel: &AtomicBool,
) -> Result<[u8; 32], CopyStreamErr> {
    seek_handle(src_h, 0).map_err(|e| CopyStreamErr::Io(e.code()))?;
    seek_handle(dst_h, 0).map_err(|e| CopyStreamErr::Io(e.code()))?;

    let sector = if dst_unbuffered {
        query_sector_size(dst_h) as usize
    } else {
        4096
    };
    let chunk_size = 64 * 1024;
    let mut src_buf = vec![0u8; chunk_size];
    let mut dst_abuf =
        AlignedBuffer::new(chunk_size, sector).map_err(|e| CopyStreamErr::Io(e.code()))?;
    let dst_slice = dst_abuf.as_mut_slice();
    let mut hasher = Sha256::new().map_err(|e| CopyStreamErr::Io(e.code()))?;

    let mut checked = 0u64;
    while checked < expected_len {
        if cancel.load(Ordering::Acquire) {
            return Err(CopyStreamErr::Cancelled);
        }
        let rem = (expected_len - checked) as usize;
        let to_read = if dst_unbuffered {
            rem.min(chunk_size).div_ceil(sector) * sector
        } else {
            rem.min(chunk_size)
        };
        let dn = read_handle(dst_h, &mut dst_slice[..to_read])
            .map_err(|e| CopyStreamErr::Io(e.code()))?;
        let want = rem.min(dn);
        if want == 0 {
            return Err(CopyStreamErr::Io(13));
        }
        let mut src_got = 0usize;
        while src_got < want {
            let sn = read_handle(src_h, &mut src_buf[src_got..want])
                .map_err(|e| CopyStreamErr::Io(e.code()))?;
            if sn == 0 {
                return Err(CopyStreamErr::Io(13));
            }
            src_got += sn;
        }
        if src_buf[..want] != dst_slice[..want] {
            return Err(CopyStreamErr::Io(13));
        }
        hasher
            .update(&dst_slice[..want])
            .map_err(|e| CopyStreamErr::Io(e.code()))?;
        checked += want as u64;
    }
    hasher.finish().map_err(|e| CopyStreamErr::Io(e.code()))
}

/// Removes ONLY destination items explicitly recorded by a cancelled/partial cross-volume move
/// as newly created by this operation (§3 lines 489–491). Never touches pre-existing items.
pub fn cleanup_unmoved_destination_copies(records: &[CreatedDestRecord]) -> (u64, u64) {
    let (removed, failed, _cancelled) =
        cleanup_unmoved_destination_copies_cancellable(records, &AtomicBool::new(false));
    (removed, failed)
}

/// Cancellable variant of `cleanup_unmoved_destination_copies`: checks `cancel` before each item,
/// during content hashing, and right before every delete commit. Returns `(removed, refused_or_failed, cancelled)`.
pub fn cleanup_unmoved_destination_copies_cancellable(
    records: &[CreatedDestRecord],
    cancel: &AtomicBool,
) -> (u64, u64, bool) {
    let o = cleanup_unmoved_destination_copies_reporting(records, cancel);
    (o.removed, o.failed, o.cancelled)
}

/// `FailedItem::op` of a copy that cleanup refused but whose delete mark could not be cleared.
pub const CLEANUP_UNCERTAIN_OP: &str = "cleanup_clear_delete_pending";

/// Result of removing recorded destination copies.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CleanupOutcome {
    pub removed: u64,
    /// Refused or failed, including `uncertain`.
    pub failed: u64,
    pub cancelled: bool,
    /// Copies whose delete mark could not be cleared after the re-check refused them: they may
    /// still disappear when the handle closes.
    pub uncertain: Vec<String>,
}

/// Same as `cleanup_unmoved_destination_copies_cancellable`, also naming uncertain copies.
pub fn cleanup_unmoved_destination_copies_reporting(
    records: &[CreatedDestRecord],
    cancel: &AtomicBool,
) -> CleanupOutcome {
    cleanup_records(records, cancel, &|_| {}, None)
}

/// Test entry point: `after_first_check` runs after an item's first verification, right before
/// it is marked delete-pending; `inject_clear` fails clearing the delete mark.
#[cfg(test)]
pub(crate) fn cleanup_with_hook(
    records: &[CreatedDestRecord],
    cancel: &AtomicBool,
    after_first_check: &dyn Fn(&CreatedDestRecord),
    inject_clear: ClearMarkInject<'_>,
) -> CleanupOutcome {
    cleanup_records(records, cancel, after_first_check, inject_clear)
}

fn cleanup_records(
    records: &[CreatedDestRecord],
    cancel: &AtomicBool,
    after_first_check: &dyn Fn(&CreatedDestRecord),
    inject_clear: ClearMarkInject<'_>,
) -> CleanupOutcome {
    let mut removed = 0u64;
    let mut failed = 0u64;
    let mut cancelled = false;
    let mut uncertain = Vec::new();
    let mut dirs_with_deleted_children: HashSet<(u64, [u8; 16])> = HashSet::new();

    // Remove files first, then newly created directories in reverse order (deepest first).
    for rec in records.iter().filter(|r| !r.is_dir) {
        if cancel.load(Ordering::Acquire) {
            cancelled = true;
            break;
        }
        match remove_single_recorded_copy(rec, false, cancel, after_first_check, inject_clear) {
            CleanupItemResult::Removed => {
                removed += 1;
                dirs_with_deleted_children.insert(rec.parent_identity);
            }
            CleanupItemResult::RefusedOrFailed => failed += 1,
            CleanupItemResult::Uncertain(path) => {
                failed += 1;
                uncertain.push(path);
            }
            CleanupItemResult::Cancelled => {
                cancelled = true;
                break;
            }
        }
    }
    if !cancelled {
        for rec in records.iter().rev().filter(|r| r.is_dir) {
            if cancel.load(Ordering::Acquire) {
                cancelled = true;
                break;
            }
            let children_removed_by_us = dirs_with_deleted_children.contains(&rec.item_identity);
            match remove_single_recorded_copy(
                rec,
                children_removed_by_us,
                cancel,
                after_first_check,
                inject_clear,
            ) {
                CleanupItemResult::Removed => {
                    removed += 1;
                    dirs_with_deleted_children.insert(rec.parent_identity);
                }
                CleanupItemResult::RefusedOrFailed => failed += 1,
                CleanupItemResult::Uncertain(path) => {
                    failed += 1;
                    uncertain.push(path);
                }
                CleanupItemResult::Cancelled => {
                    cancelled = true;
                    break;
                }
            }
        }
    }
    CleanupOutcome {
        removed,
        failed,
        cancelled,
        uncertain,
    }
}

/// Test-only failure injection for clearing a cleanup delete mark (always `None` in release).
type ClearMarkInject<'a> = Option<&'a dyn Fn(&[u16]) -> Option<u32>>;

enum CleanupItemResult {
    Removed,
    RefusedOrFailed,
    Cancelled,
    /// Not removed on purpose, but its delete mark could not be cleared (path for the report).
    Uncertain(String),
}

/// Safely deletes ONE recorded destination copy ONLY IF:
/// 1. `cancel` is not set before opening, during hashing, or right before deletion;
/// 2. The parent folder's `(volume_serial, file_id)` matches `rec.parent_identity`;
/// 3. The relative child's `(volume_serial, file_id)` matches `rec.item_identity` and is NOT a
///    name-surrogate reparse point;
/// 4. For a directory: it is still empty, its `ChangeTime`/`LastWriteTime` match (unless this
///    cleanup call itself removed an unmoved child from inside it), AND its stream set matches by
///    name, length, and SHA-256 content hash;
/// 5. For a file: its size, `ChangeTime`, `LastWriteTime`, main stream SHA-256, and every named
///    stream (name, length, and SHA-256) are unchanged since creation (even same-length edits
///    keep the copy!).
fn remove_single_recorded_copy(
    rec: &CreatedDestRecord,
    children_removed_by_us: bool,
    cancel: &AtomicBool,
    after_first_check: &dyn Fn(&CreatedDestRecord),
    inject_clear: ClearMarkInject<'_>,
) -> CleanupItemResult {
    if cancel.load(Ordering::Acquire) {
        return CleanupItemResult::Cancelled;
    }
    let Ok(parent_cstr) = rec.parent.extended_cstr() else {
        return CleanupItemResult::RefusedOrFailed;
    };
    let Ok(parent_h) =
        open_existing_dir_follow(&parent_cstr, OpenAccess::DirHold, ShareMode::ReadWrite)
    else {
        return CleanupItemResult::RefusedOrFailed;
    };
    if cancel.load(Ordering::Acquire) {
        return CleanupItemResult::Cancelled;
    }
    let Ok(actual_parent_id) = query_file_identity(&parent_h) else {
        return CleanupItemResult::RefusedOrFailed;
    };
    if (actual_parent_id.volume_serial, actual_parent_id.file_id) != rec.parent_identity {
        // Parent link was swapped or replaced -> refuse to delete!
        return CleanupItemResult::RefusedOrFailed;
    }

    let share = if rec.is_dir {
        ShareMode::ReadWrite
    } else {
        ShareMode::ReadOnly
    };
    let Ok(item_h) = open_relative_existing(
        &parent_h,
        &rec.leaf_name,
        OpenAccess::DirHoldDelete,
        share,
        false,
    ) else {
        return CleanupItemResult::RefusedOrFailed; // missing or locked/replaced
    };
    if cancel.load(Ordering::Acquire) {
        return CleanupItemResult::Cancelled;
    }

    let Ok(tag) = query_attribute_tag(&item_h) else {
        return CleanupItemResult::RefusedOrFailed;
    };
    if tag.reparse_kind().is_name_surrogate() || tag.is_dir() != rec.is_dir {
        return CleanupItemResult::RefusedOrFailed;
    }
    let Ok(actual_item_id) = query_file_identity(&item_h) else {
        return CleanupItemResult::RefusedOrFailed;
    };
    if (actual_item_id.volume_serial, actual_item_id.file_id) != rec.item_identity {
        // Item with the same name was replaced -> refuse to delete!
        return CleanupItemResult::RefusedOrFailed;
    }

    let Ok(cur_basic) = query_basic_info(&item_h) else {
        return CleanupItemResult::RefusedOrFailed;
    };

    if rec.is_dir {
        if !list_dir_children_with_ids(&item_h, cancel).is_ok_and(|c| c.is_empty()) {
            return if cancel.load(Ordering::Acquire) {
                CleanupItemResult::Cancelled
            } else {
                CleanupItemResult::RefusedOrFailed
            };
        }
        if !children_removed_by_us {
            if cur_basic.last_write_time != rec.expected_last_write_time {
                return CleanupItemResult::RefusedOrFailed;
            }
            if rec.expected_change_time != 0 && cur_basic.change_time != rec.expected_change_time {
                return CleanupItemResult::RefusedOrFailed;
            }
        }
    } else {
        let Ok(cur_size) = query_file_size(&item_h) else {
            return CleanupItemResult::RefusedOrFailed;
        };
        if cur_size != rec.expected_size
            || cur_basic.last_write_time != rec.expected_last_write_time
        {
            return CleanupItemResult::RefusedOrFailed;
        }
        if rec.expected_change_time != 0 && cur_basic.change_time != rec.expected_change_time {
            return CleanupItemResult::RefusedOrFailed;
        }
        let Some(exp_main_hash) = rec.expected_main_sha256 else {
            return CleanupItemResult::RefusedOrFailed;
        };
        match sha256_handle(&item_h, cancel) {
            Ok(h) if h == exp_main_hash => {}
            Err(CopyStreamErr::Cancelled) => return CleanupItemResult::Cancelled,
            _ => return CleanupItemResult::RefusedOrFailed,
        }
    }

    // Verify named streams by name, length, AND content hash, keeping every checked stream handle
    // held (write-denied) across the delete commit.
    let pinned_streams = match hash_recorded_streams(rec, &item_h, None, cancel) {
        Ok(p) => p,
        Err(r) => return r,
    };

    if tag.is_readonly() {
        // Only clear read-only if we ourselves copied the read-only attribute at creation time.
        if !rec.expected_was_readonly || clear_readonly_on_handle(&item_h, tag.attrs).is_err() {
            return CleanupItemResult::RefusedOrFailed;
        }
    }
    after_first_check(rec);
    if cancel.load(Ordering::Acquire) {
        return CleanupItemResult::Cancelled;
    }

    // Same pattern as the move's step 4: mark delete-pending (no new opens or streams from here),
    // re-enumerate and hash through the held handles, and commit only on an exact match.
    if set_delete_pending_classic(&item_h, true).is_err() {
        return CleanupItemResult::RefusedOrFailed;
    }
    let post = hash_recorded_streams(rec, &item_h, Some(&pinned_streams), cancel);
    // Re-read cancellation AFTER the blocking re-check.
    let verdict = match post {
        Ok(_) if cancel.load(Ordering::Acquire) => CleanupItemResult::Cancelled,
        Ok(_) => {
            if delete_by_handle_posix(&item_h).is_ok() {
                return CleanupItemResult::Removed;
            }
            CleanupItemResult::RefusedOrFailed
        }
        Err(r) => r,
    };
    let path = rec.parent.join_child(&rec.leaf_name).to_lossy_utf8();
    let clear = || match inject_clear
        .and_then(|h| h(&rec.parent.join_child(&rec.leaf_name).display_utf16()))
    {
        Some(code) => Err(WinError(code)),
        None => set_delete_pending_classic(&item_h, false),
    };
    // One retry; if the mark still cannot be cleared, the copy (with whatever was added to it)
    // may go when the handle closes, so it is reported as uncertain, never as kept.
    if clear().is_err() && clear().is_err() {
        log::warn!("could not clear delete mark on '{path}'");
        return CleanupItemResult::Uncertain(path);
    }
    verdict
}

/// Hashes every named stream of `item_h` and compares the set with `rec`. The first call opens
/// each stream write-denied and returns the handles; a re-check passes them as `pinned`, so a
/// stream that was not there at the first call fails the match (no new stream can be opened once
/// the item is delete-pending).
fn hash_recorded_streams(
    rec: &CreatedDestRecord,
    item_h: &WinHandle,
    pinned: Option<&[(Vec<u16>, WinHandle)]>,
    cancel: &AtomicBool,
) -> Result<Vec<(Vec<u16>, WinHandle)>, CleanupItemResult> {
    let cur_vol_streams = query_volume_stream_support(item_h);
    let exp_streams = match &rec.expected_streams {
        ExpectedStreams::UnsupportedVolume => {
            return if cur_vol_streams == VolumeStreamSupport::Unsupported {
                Ok(Vec::new())
            } else {
                Err(CleanupItemResult::RefusedOrFailed)
            };
        }
        ExpectedStreams::Verified(exp) => exp,
    };
    if cur_vol_streams != VolumeStreamSupport::Supported {
        return Err(CleanupItemResult::RefusedOrFailed);
    }
    let cur_list = enumerate_streams(item_h).map_err(|_| CleanupItemResult::RefusedOrFailed)?;
    let mut opened: Vec<(Vec<u16>, WinHandle)> = Vec::new();
    let mut cur_hashes: Vec<VerifiedStreamHash> = Vec::new();
    for st in cur_list {
        if is_default_data_stream(&st.name) {
            continue;
        }
        if cancel.load(Ordering::Acquire) {
            return Err(CleanupItemResult::Cancelled);
        }
        let lower = ascii_lower_utf16(&st.name);
        let held = pinned.and_then(|p| p.iter().find(|(n, _)| *n == lower).map(|(_, h)| h));
        let fresh = if pinned.is_none() {
            Some(
                open_relative_stream_existing(
                    item_h,
                    &st.name,
                    OpenAccess::StreamRead,
                    ShareMode::ReadDelete,
                )
                .map_err(|_| CleanupItemResult::RefusedOrFailed)?,
            )
        } else {
            None
        };
        let Some(sh) = held.or(fresh.as_ref()) else {
            return Err(CleanupItemResult::RefusedOrFailed);
        };
        let sz = query_file_size(sh).map_err(|_| CleanupItemResult::RefusedOrFailed)?;
        let hash = match sha256_handle(sh, cancel) {
            Ok(h) => h,
            Err(CopyStreamErr::Cancelled) => return Err(CleanupItemResult::Cancelled),
            Err(CopyStreamErr::Io(_)) => return Err(CleanupItemResult::RefusedOrFailed),
        };
        cur_hashes.push(VerifiedStreamHash::new(&st.name, sz, hash));
        if let Some(h) = fresh {
            opened.push((lower, h));
        }
    }
    cur_hashes.sort();
    if cur_hashes.as_slice() != exp_streams.as_slice() {
        return Err(CleanupItemResult::RefusedOrFailed);
    }
    Ok(opened)
}

/// Best-effort pre-scan of item count and total bytes (NEVER traverses name-surrogate links!).
fn scan_items_totals(items: &[(WidePath, Vec<u16>)], cancel: &AtomicBool) -> (u64, u64) {
    let mut count = 0u64;
    let mut bytes = 0u64;
    for (parent, name) in items {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let Ok(parent_cstr) = parent.extended_cstr() else {
            continue;
        };
        let Ok(parent_h) =
            open_existing_dir_follow(&parent_cstr, OpenAccess::DirHold, ShareMode::All)
        else {
            continue;
        };
        scan_child(&parent_h, name, cancel, &mut count, &mut bytes);
    }
    (count, bytes)
}

fn scan_child(
    parent_h: &WinHandle,
    name: &[u16],
    cancel: &AtomicBool,
    count: &mut u64,
    bytes: &mut u64,
) {
    if cancel.load(Ordering::Acquire) {
        return;
    }
    let Ok(h) = open_relative_existing(parent_h, name, OpenAccess::DirHold, ShareMode::All, false)
        .or_else(|_| {
            open_relative_existing(
                parent_h,
                name,
                OpenAccess::ReparseRead,
                ShareMode::All,
                false,
            )
        })
    else {
        *count += 1;
        return;
    };
    let Ok(tag) = query_attribute_tag(&h) else {
        *count += 1;
        return;
    };
    if tag.reparse_kind().is_name_surrogate() {
        *count += 1;
        return;
    }
    if tag.is_dir() {
        *count += 1;
        if let Ok(children) = list_dir_children_with_ids(&h, cancel) {
            for c in children {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                if (c.attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
                    && (c.attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0
                {
                    scan_child(&h, &c.name, cancel, count, bytes);
                } else {
                    *count += 1;
                    *bytes = bytes.saturating_add(c.size);
                }
            }
        }
    } else {
        *count += 1;
        if let Ok(sz) = query_file_size(&h) {
            *bytes = bytes.saturating_add(sz);
        }
    }
}

fn err_code(e: &Error) -> u32 {
    match e {
        Error::Io { code, .. } => *code,
        Error::Cancelled => 995, // ERROR_OPERATION_ABORTED
        Error::Config(_) => ERROR_INVALID_PARAMETER,
    }
}

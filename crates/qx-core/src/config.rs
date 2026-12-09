//! Persistent settings, saved folder sets, and session state (docs/architecture.md §6, §7).
//!
//! - `%APPDATA%\quad-explorer\settings.toml` holds settings and saved folder sets (roaming).
//! - `%LOCALAPPDATA%\quad-explorer\session.toml` holds session state (machine-local).
//! - Portable mode: if `settings.toml` exists next to the executable, settings, session, and logs
//!   all live beside the executable.
//! - Writes are atomic: write to a sibling `.tmp` file, flush with `sync_all()`, then atomically
//!   replace via `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`.
//! - Corrupt, unreadable, or newer-version files never stop startup: defaults are used, the bad
//!   file is moved aside (or write-protected if moving fails), and a warning is logged.
//! - Partial field errors fall back to defaults per field, log a warning, and mark the file
//!   write-protected so the app never silently rewrites a file while it has errors.
//! - Paths are stored losslessly: valid UTF-16 as a plain TOML string, paths containing unpaired
//!   surrogates as `{ utf16 = "..." }` uppercase hex code units.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use log::LevelFilter;

use crate::{Error, Lang, LayoutMode, MAX_CACHED_HIDDEN_TABS, SortColumn, SortSpec, WidePath};

/// Current schema version written to `settings.toml` and `session.toml`.
pub const CONFIG_VERSION: u32 = 1;

/// Maximum saved folder sets retained in `settings.toml`.
pub const MAX_FOLDER_SETS: usize = 64;

/// Maximum Unicode scalar values in a folder-set name.
pub const MAX_FOLDER_SET_NAME_LEN: usize = 128;

/// Returns `true` if `name` is valid for storage and Win32 menu display:
/// non-empty after trimming, within `MAX_FOLDER_SET_NAME_LEN`, and free of embedded NUL or
/// control characters (including `\t`, `\r`, `\n`, C0/C1 controls).
pub fn is_valid_folder_set_name(name: &str) -> bool {
    if name.chars().any(char::is_control) {
        return false;
    }
    let trimmed = name.trim();
    !trimmed.is_empty() && trimmed.chars().count() <= MAX_FOLDER_SET_NAME_LEN
}

/// Minimum / maximum allowed value for `max_cached_hidden_tabs`.
pub const MIN_HIDDEN_TAB_CACHE: usize = 1;
pub const MAX_HIDDEN_TAB_CACHE: usize = 256;

/// Default column widths in 96-DPI logical pixels (Name fills the remaining width).
pub const DEFAULT_COL_SIZE_W: u16 = 96;
pub const DEFAULT_COL_MODIFIED_W: u16 = 132;
pub const DEFAULT_COL_TYPE_W: u16 = 128;
pub const MIN_COL_WIDTH: u16 = 40;
pub const MAX_COL_WIDTH: u16 = 600;

const MIN_SPLIT_RATIO: f32 = 0.15;
const MAX_SPLIT_RATIO: f32 = 0.85;

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Resolved per-user (or portable) configuration, session, and log paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPaths {
    pub settings_path: PathBuf,
    pub session_path: PathBuf,
    pub log_dir: PathBuf,
    pub portable: bool,
}

impl ConfigPaths {
    /// Resolves paths from the current executable directory and `%APPDATA%` / `%LOCALAPPDATA%`.
    pub fn resolve() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
        let local_appdata = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        Self::resolve_with(
            exe_dir.as_deref(),
            appdata.as_deref(),
            local_appdata.as_deref(),
        )
    }

    /// Deterministic resolution helper (pure/testable without mutating process env vars).
    pub fn resolve_with(
        exe_dir: Option<&Path>,
        appdata: Option<&Path>,
        local_appdata: Option<&Path>,
    ) -> Self {
        if let Some(dir) = exe_dir
            && fs::symlink_metadata(dir.join("settings.toml"))
                .is_ok_and(|m| m.file_type().is_file())
        {
            return Self {
                settings_path: dir.join("settings.toml"),
                session_path: dir.join("session.toml"),
                log_dir: dir.join("logs"),
                portable: true,
            };
        }
        let local_base = local_appdata
            .map(Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir)
            .join("quad-explorer");
        let roaming_base = appdata
            .map(Path::to_path_buf)
            .map(|p| p.join("quad-explorer"))
            .unwrap_or_else(|| local_base.clone());
        Self {
            settings_path: roaming_base.join("settings.toml"),
            session_path: local_base.join("session.toml"),
            log_dir: local_base.join("logs"),
            portable: false,
        }
    }

    /// Places all config, session, and log files inside one directory (for tests and isolation).
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            settings_path: dir.join("settings.toml"),
            session_path: dir.join("session.toml"),
            log_dir: dir.join("logs"),
            portable: false,
        }
    }
}

/// Outcome of loading `settings.toml` or `session.toml`.
#[derive(Debug, Clone)]
pub struct LoadOutcome<T> {
    pub value: T,
    /// `true` if a file was present on disk.
    pub existed: bool,
    /// `true` when the file currently on disk contains errors and must NOT be overwritten.
    pub write_protected: bool,
    /// Preserved path if a corrupt or newer-version file was moved aside.
    pub moved_aside: Option<PathBuf>,
    /// Human-readable warnings to log via `log::warn!`.
    pub warnings: Vec<String>,
}

impl<T: Default> LoadOutcome<T> {
    fn missing() -> Self {
        Self {
            value: T::default(),
            existed: false,
            write_protected: false,
            moved_aside: None,
            warnings: Vec::new(),
        }
    }

    /// Whether `path` exists, without reading it, with the same `existed`/`write_protected`
    /// verdicts a full load gives for a missing, non-regular or uninspectable path.
    pub fn existence_only(path: &Path) -> Self {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::missing(),
            meta => Self {
                existed: true,
                write_protected: !meta.is_ok_and(|m| m.file_type().is_file()),
                ..Self::missing()
            },
        }
    }
}

/// Logical 96-DPI column widths for Size, Modified, and Type (Name fills remaining space).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnWidths {
    pub size: u16,
    pub modified: u16,
    pub kind: u16,
}

impl Default for ColumnWidths {
    fn default() -> Self {
        Self {
            size: DEFAULT_COL_SIZE_W,
            modified: DEFAULT_COL_MODIFIED_W,
            kind: DEFAULT_COL_TYPE_W,
        }
    }
}

impl ColumnWidths {
    pub const fn clamped(self) -> Self {
        Self {
            size: clamp_u16(self.size, MIN_COL_WIDTH, MAX_COL_WIDTH),
            modified: clamp_u16(self.modified, MIN_COL_WIDTH, MAX_COL_WIDTH),
            kind: clamp_u16(self.kind, MIN_COL_WIDTH, MAX_COL_WIDTH),
        }
    }
}

const fn clamp_u16(v: u16, lo: u16, hi: u16) -> u16 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

/// One pane inside a saved folder set (docs/architecture.md §6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSetPane {
    pub tabs: Vec<WidePath>,
    pub active_tab: usize,
}

/// A named layout + tabs per pane stored in `settings.toml` (§6, §7).
#[derive(Debug, Clone, PartialEq)]
pub struct FolderSet {
    pub name: String,
    pub layout: LayoutMode,
    pub split_x: f32,
    pub split_y: f32,
    pub panes: Vec<FolderSetPane>,
}

/// Application settings stored in `%APPDATA%\quad-explorer\settings.toml`.
///
/// Contains only settings specified in `docs/architecture.md` (no telemetry, no themes).
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub log_level: LevelFilter,
    pub lang: Lang,
    pub max_cached_hidden_tabs: usize,
    pub restore_session: bool,
    pub folder_sets: Vec<FolderSet>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            log_level: LevelFilter::Warn,
            lang: Lang::En,
            max_cached_hidden_tabs: MAX_CACHED_HIDDEN_TABS,
            restore_session: true,
            folder_sets: Vec::new(),
        }
    }
}

impl Settings {
    /// Loads settings from `path`, falling back safely on missing, corrupt, unreadable,
    /// newer-version, or partially invalid files.
    pub fn load(path: &Path) -> LoadOutcome<Self> {
        load_toml_file(path, "settings", parse_settings_table)
    }

    /// Non-mutating inspection of `settings.toml` (never renames or modifies `path`).
    pub(crate) fn inspect(path: &Path) -> FileInspection<Self> {
        inspect_toml_file(path, "settings", parse_settings_table)
    }

    /// Serializes and atomically writes settings to `path`.
    pub fn save(&self, path: &Path) -> Result<(), Error> {
        let toml_str = self.to_toml_string()?;
        atomic_write(path, toml_str.as_bytes())
    }

    /// Serializes and atomically writes settings to `path`, checking `gate` immediately before
    /// publishing the atomic rename so a cancelled/timed-out save never commits late.
    pub(crate) fn save_cancellable(
        &self,
        path: &Path,
        gate: &SavePublishGate,
        #[cfg(any(test, feature = "test-hooks"))] before_publish: Option<&dyn Fn(&Path)>,
        #[cfg(any(test, feature = "test-hooks"))] during_publish: Option<&dyn Fn(&Path)>,
        #[cfg(any(test, feature = "test-hooks"))] after_publish: Option<&dyn Fn(&Path)>,
    ) -> Result<(), Error> {
        if gate.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let toml_str = self.to_toml_string()?;
        let _ = atomic_write_cancellable(
            path,
            toml_str.as_bytes(),
            Some(gate),
            None,
            false,
            #[cfg(any(test, feature = "test-hooks"))]
            before_publish,
            #[cfg(any(test, feature = "test-hooks"))]
            during_publish,
            #[cfg(any(test, feature = "test-hooks"))]
            after_publish,
        )?;
        Ok(())
    }

    /// Renders settings to canonical TOML text.
    pub fn to_toml_string(&self) -> Result<String, Error> {
        let mut root = toml::Table::new();
        root.insert(
            "version".into(),
            toml::Value::Integer(i64::from(CONFIG_VERSION)),
        );
        root.insert(
            "log_level".into(),
            toml::Value::String(level_to_str(self.log_level).into()),
        );
        root.insert(
            "lang".into(),
            toml::Value::String(lang_to_str(self.lang).into()),
        );
        root.insert(
            "max_cached_hidden_tabs".into(),
            toml::Value::Integer(
                self.max_cached_hidden_tabs
                    .clamp(MIN_HIDDEN_TAB_CACHE, MAX_HIDDEN_TAB_CACHE) as i64,
            ),
        );
        root.insert(
            "restore_session".into(),
            toml::Value::Boolean(self.restore_session),
        );

        if !self.folder_sets.is_empty() {
            let mut sets = Vec::with_capacity(self.folder_sets.len().min(MAX_FOLDER_SETS));
            for fs_item in self.folder_sets.iter().take(MAX_FOLDER_SETS) {
                let mut t = toml::Table::new();
                t.insert("name".into(), toml::Value::String(fs_item.name.clone()));
                t.insert(
                    "layout".into(),
                    toml::Value::String(layout_to_str(fs_item.layout).into()),
                );
                t.insert(
                    "split_x".into(),
                    toml::Value::Float(f64::from(
                        fs_item.split_x.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO),
                    )),
                );
                t.insert(
                    "split_y".into(),
                    toml::Value::Float(f64::from(
                        fs_item.split_y.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO),
                    )),
                );
                let mut panes_arr = Vec::with_capacity(fs_item.panes.len().min(4));
                for p in fs_item.panes.iter().take(4) {
                    let mut pt = toml::Table::new();
                    let active = if p.tabs.is_empty() {
                        0
                    } else {
                        p.active_tab.min(p.tabs.len() - 1)
                    };
                    pt.insert("active_tab".into(), toml::Value::Integer(active as i64));
                    let tabs_arr: Vec<toml::Value> = p.tabs.iter().map(encode_wide_path).collect();
                    pt.insert("tabs".into(), toml::Value::Array(tabs_arr));
                    panes_arr.push(toml::Value::Table(pt));
                }
                t.insert("panes".into(), toml::Value::Array(panes_arr));
                sets.push(toml::Value::Table(t));
            }
            root.insert("folder_sets".into(), toml::Value::Array(sets));
        }

        toml::to_string_pretty(&root).map_err(|e| Error::Config(e.to_string()))
    }

    /// Inserts or replaces (case-insensitively by name) a saved folder set.
    pub fn upsert_folder_set(&mut self, mut set: FolderSet) -> bool {
        if !is_valid_folder_set_name(&set.name) || set.panes.is_empty() {
            return false;
        }
        let trimmed = set.name.trim().to_string();
        set.name = trimmed;
        set.split_x = clamp_ratio(set.split_x);
        set.split_y = clamp_ratio(set.split_y);
        set.panes.truncate(4);
        if let Some(existing) = self
            .folder_sets
            .iter_mut()
            .find(|s| s.name.eq_ignore_ascii_case(&set.name))
        {
            *existing = set;
            return true;
        }
        if self.folder_sets.len() >= MAX_FOLDER_SETS {
            return false;
        }
        self.folder_sets.push(set);
        true
    }

    /// Removes a saved folder set by name (case-insensitive), returning `true` if removed.
    pub fn delete_folder_set(&mut self, name: &str) -> bool {
        let before = self.folder_sets.len();
        self.folder_sets
            .retain(|s| !s.name.eq_ignore_ascii_case(name));
        self.folder_sets.len() != before
    }

    /// Looks up a saved folder set by name (case-insensitive).
    pub fn find_folder_set(&self, name: &str) -> Option<&FolderSet> {
        self.folder_sets
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name))
    }
}

/// Restored top-level window placement (screen coordinates + maximized flag).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowBounds {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
}

/// One persisted tab inside a pane's session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTab {
    pub path: WidePath,
    pub sort: SortSpec,
}

/// One persisted pane inside `SessionState`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPane {
    pub tabs: Vec<SessionTab>,
    pub active_tab: usize,
    pub columns: ColumnWidths,
}

/// Machine-local session snapshot stored in `%LOCALAPPDATA%\quad-explorer\session.toml`.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionState {
    pub layout: LayoutMode,
    pub split_x: f32,
    pub split_y: f32,
    pub active_pane: usize,
    pub window: Option<WindowBounds>,
    pub panes: Vec<SessionPane>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            layout: LayoutMode::Four,
            split_x: 0.5,
            split_y: 0.5,
            active_pane: 0,
            window: None,
            panes: Vec::new(),
        }
    }
}

/// Result of `SessionState::save_checked`, which validates any existing session file on disk
/// before replacing it so corrupt, newer-version, or write-protected files are never clobbered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionSaveOutcome {
    Saved {
        moved_aside: Option<PathBuf>,
        warnings: Vec<String>,
    },
    SkippedWriteProtected {
        warnings: Vec<String>,
    },
    /// A `create_only` save found `path` already present (another instance created it after our
    /// startup read): that file was left byte-identical and our temp file was discarded.
    SkippedAlreadyExists {
        warnings: Vec<String>,
    },
}

impl SessionState {
    /// Loads session state from `path`, handling corrupt, unreadable, newer-version, or partial
    /// errors safely without failing startup.
    pub fn load(path: &Path) -> LoadOutcome<Self> {
        load_toml_file(path, "session", parse_session_table)
    }

    /// Serializes and atomically writes session state to `path`.
    pub fn save(&self, path: &Path) -> Result<(), Error> {
        let toml_str = self.to_toml_string()?;
        atomic_write(path, toml_str.as_bytes())
    }

    /// Validates any existing file at `path` before replacing it:
    /// - If the file is missing or valid, writes `self` atomically.
    /// - If the file is corrupt or a newer schema version, keeps its original bytes aside only as
    ///   part of the commit, then writes `self` atomically (or skips if moving aside failed).
    /// - If the file has partial errors, is locked, or is not a regular file (`write_protected`),
    ///   leaves it untouched and returns `SessionSaveOutcome::SkippedWriteProtected`.
    pub fn save_checked(&self, path: &Path) -> Result<SessionSaveOutcome, Error> {
        let gate = SavePublishGate::new();
        self.save_checked_cancellable(
            path,
            &gate,
            false,
            #[cfg(any(test, feature = "test-hooks"))]
            None,
            #[cfg(any(test, feature = "test-hooks"))]
            None,
            #[cfg(any(test, feature = "test-hooks"))]
            None,
        )
    }

    /// Cancellable variant of `save_checked` used by `ConfigWorker` during shutdown:
    /// - Validates any existing file at `path` WITHOUT renaming it during preparation.
    /// - Moves a corrupt or newer-schema original aside ONLY as part of the commit, after `gate`
    ///   allows publication. If shutdown cancels before the gate, `session.toml` stays at its
    ///   original path with its exact original bytes unchanged.
    /// - `create_only` (startup proved the file absent): never replaces a file that appeared
    ///   before inspection or between inspection and the no-replace rename.
    pub(crate) fn save_checked_cancellable(
        &self,
        path: &Path,
        gate: &SavePublishGate,
        create_only: bool,
        #[cfg(any(test, feature = "test-hooks"))] before_publish: Option<&dyn Fn(&Path)>,
        #[cfg(any(test, feature = "test-hooks"))] during_publish: Option<&dyn Fn(&Path)>,
        #[cfg(any(test, feature = "test-hooks"))] after_publish: Option<&dyn Fn(&Path)>,
    ) -> Result<SessionSaveOutcome, Error> {
        if gate.is_cancelled() {
            return Err(Error::Cancelled);
        }

        let already_exists = || {
            gate.mark_failed();
            SessionSaveOutcome::SkippedAlreadyExists {
                warnings: vec![format!(
                    "'{}' was created by another instance after startup; leaving it untouched",
                    path.display()
                )],
            }
        };
        // Pure non-mutating inspection: NEVER rename or modify `path` before `gate.begin_publish()`.
        let (backup_suffix, mut warnings) =
            match inspect_toml_file(path, "session", parse_session_table) {
                FileInspection::Missing => (None, Vec::new()),
                _ if create_only => return Ok(already_exists()),
                FileInspection::NotRegularFile { warning }
                | FileInspection::ReadError { warning } => {
                    gate.mark_failed();
                    return Ok(SessionSaveOutcome::SkippedWriteProtected {
                        warnings: vec![warning],
                    });
                }
                FileInspection::Parsed {
                    warnings,
                    write_protected,
                    ..
                } => {
                    if write_protected {
                        gate.mark_failed();
                        return Ok(SessionSaveOutcome::SkippedWriteProtected { warnings });
                    }
                    (None, warnings)
                }
                FileInspection::Corrupt { suffix, warning }
                | FileInspection::NewerVersion { suffix, warning } => (Some(suffix), vec![warning]),
            };

        if gate.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let toml_str = self.to_toml_string()?;
        let outcome = atomic_write_cancellable(
            path,
            toml_str.as_bytes(),
            Some(gate),
            backup_suffix.as_deref(),
            create_only,
            #[cfg(any(test, feature = "test-hooks"))]
            before_publish,
            #[cfg(any(test, feature = "test-hooks"))]
            during_publish,
            #[cfg(any(test, feature = "test-hooks"))]
            after_publish,
        )?;
        if !outcome.committed && create_only {
            return Ok(already_exists());
        }
        if !outcome.committed {
            return Ok(SessionSaveOutcome::SkippedWriteProtected { warnings });
        }
        if let Some(ref aside) = outcome.moved_aside {
            warnings.push(format!(
                "preserved previous session file at '{}'",
                aside.display()
            ));
        }
        Ok(SessionSaveOutcome::Saved {
            moved_aside: outcome.moved_aside,
            warnings,
        })
    }

    /// Renders session state to canonical TOML text.
    pub fn to_toml_string(&self) -> Result<String, Error> {
        let mut root = toml::Table::new();
        root.insert(
            "version".into(),
            toml::Value::Integer(i64::from(CONFIG_VERSION)),
        );
        root.insert(
            "layout".into(),
            toml::Value::String(layout_to_str(self.layout).into()),
        );
        root.insert(
            "split_x".into(),
            toml::Value::Float(f64::from(clamp_ratio(self.split_x))),
        );
        root.insert(
            "split_y".into(),
            toml::Value::Float(f64::from(clamp_ratio(self.split_y))),
        );
        let active_pane = if self.panes.is_empty() {
            0
        } else {
            self.active_pane.min(self.panes.len() - 1)
        };
        root.insert(
            "active_pane".into(),
            toml::Value::Integer(active_pane as i64),
        );

        if let Some(w) = self.window {
            let mut wt = toml::Table::new();
            wt.insert("left".into(), toml::Value::Integer(i64::from(w.left)));
            wt.insert("top".into(), toml::Value::Integer(i64::from(w.top)));
            wt.insert("width".into(), toml::Value::Integer(i64::from(w.width)));
            wt.insert("height".into(), toml::Value::Integer(i64::from(w.height)));
            wt.insert("maximized".into(), toml::Value::Boolean(w.maximized));
            root.insert("window".into(), toml::Value::Table(wt));
        }

        let mut panes_arr = Vec::with_capacity(self.panes.len().min(4));
        for pane in self.panes.iter().take(4) {
            let mut pt = toml::Table::new();
            let active_tab = if pane.tabs.is_empty() {
                0
            } else {
                pane.active_tab.min(pane.tabs.len() - 1)
            };
            pt.insert("active_tab".into(), toml::Value::Integer(active_tab as i64));

            let cols = pane.columns.clamped();
            let mut ct = toml::Table::new();
            ct.insert("size".into(), toml::Value::Integer(i64::from(cols.size)));
            ct.insert(
                "modified".into(),
                toml::Value::Integer(i64::from(cols.modified)),
            );
            ct.insert("type".into(), toml::Value::Integer(i64::from(cols.kind)));
            pt.insert("columns".into(), toml::Value::Table(ct));

            let mut tabs_arr = Vec::with_capacity(pane.tabs.len());
            for tab in &pane.tabs {
                let mut tt = toml::Table::new();
                tt.insert("path".into(), encode_wide_path(&tab.path));
                tt.insert(
                    "sort_column".into(),
                    toml::Value::String(sort_col_to_str(tab.sort.column).into()),
                );
                tt.insert(
                    "sort_descending".into(),
                    toml::Value::Boolean(tab.sort.descending),
                );
                tabs_arr.push(toml::Value::Table(tt));
            }
            pt.insert("tabs".into(), toml::Value::Array(tabs_arr));
            panes_arr.push(toml::Value::Table(pt));
        }
        root.insert("panes".into(), toml::Value::Array(panes_arr));

        toml::to_string_pretty(&root).map_err(|e| Error::Config(e.to_string()))
    }
}

// =================================================================================================
// Lossless UTF-16 WidePath TOML encoding (§7)
// =================================================================================================

/// Encodes `path` losslessly: valid UTF-16 as a plain TOML string, unpaired surrogates as
/// `{ utf16 = "..." }` uppercase hex code units.
pub fn encode_wide_path(path: &WidePath) -> toml::Value {
    let units = path.display_utf16();
    if let Ok(s) = String::from_utf16(&units) {
        return toml::Value::String(s);
    }
    let mut hex = String::with_capacity(units.len() * 4);
    for &u in &units {
        let _ = write!(hex, "{u:04X}");
    }
    let mut tbl = toml::Table::new();
    tbl.insert("utf16".into(), toml::Value::String(hex));
    toml::Value::Table(tbl)
}

/// Decodes a `WidePath` from either a TOML string or `{ utf16 = "..." }` hex table.
/// Rejects relative paths, empty paths, invalid hex, and embedded NULs.
pub fn decode_wide_path(val: &toml::Value) -> Result<WidePath, String> {
    let units: Vec<u16> = match val {
        toml::Value::String(s) => s.encode_utf16().collect(),
        toml::Value::Table(tbl) => {
            if tbl.len() != 1 {
                return Err("utf16 path table must contain only the `utf16` key".into());
            }
            let hex = tbl
                .get("utf16")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| "utf16 path table missing string `utf16`".to_string())?;
            decode_utf16_hex(hex)?
        }
        _ => return Err("path must be a string or { utf16 = \"...\" } table".into()),
    };
    if units.is_empty() || units.contains(&0) {
        return Err("path is empty or contains NUL".into());
    }
    if !is_absolute_utf16(&units) {
        return Err("path must be absolute".into());
    }
    WidePath::from_utf16(&units).map_err(|e| e.to_string())
}

fn decode_utf16_hex(hex: &str) -> Result<Vec<u16>, String> {
    if hex.is_empty() || !hex.len().is_multiple_of(4) || !hex.is_ascii() {
        return Err("invalid utf16 hex length or encoding".into());
    }
    let bytes = hex.as_bytes();
    let (chunks, rem) = bytes.as_chunks::<4>();
    if !rem.is_empty() {
        return Err("invalid utf16 hex length or encoding".into());
    }
    let mut out = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let mut v = 0u16;
        for &b in chunk {
            let nibble = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => return Err("invalid hex digit in utf16 path".into()),
            };
            v = (v << 4) | u16::from(nibble);
        }
        if v == 0 {
            return Err("embedded NUL in utf16 path".into());
        }
        out.push(v);
    }
    Ok(out)
}

fn is_absolute_utf16(units: &[u16]) -> bool {
    const BS: u16 = b'\\' as u16;
    const SL: u16 = b'/' as u16;
    const Q: u16 = b'?' as u16;
    const COL: u16 = b':' as u16;

    // Verbatim extended path `\\?\...`
    if units.len() > 4 && units[0] == BS && units[1] == BS && units[2] == Q && units[3] == BS {
        return true;
    }
    // UNC path `\\server\share...`
    if units.len() >= 5 && units[0] == BS && units[1] == BS && units[2] != BS && units[2] != Q {
        let rest = &units[2..];
        if let Some(sep) = rest.iter().position(|&c| c == BS || c == SL) {
            return sep > 0 && sep + 1 < rest.len() && rest[sep + 1] != BS && rest[sep + 1] != SL;
        }
    }
    // Drive letter `X:\...` or `X:/...`
    if units.len() >= 3 && units[1] == COL && (units[2] == BS || units[2] == SL) {
        let d = units[0];
        return (u16::from(b'A')..=u16::from(b'Z')).contains(&d)
            || (u16::from(b'a')..=u16::from(b'z')).contains(&d);
    }
    false
}

// =================================================================================================
// Atomic file write & bad-file preservation
// =================================================================================================

const MAX_ATOMIC_TMP_ATTEMPTS: usize = 64;

/// Atomic lifecycle of a single config/session save operation, shared between the worker and the
/// bounded shutdown path so a timed-out save never commits late and an in-flight replace is
/// reported as having an unknown outcome rather than "skipped".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum SavePhase {
    Preparing = 0,
    Cancelled = 1,
    Publishing = 2,
    Committed = 3,
    Failed = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SaveCancelResult {
    CancelledBeforePublish,
    PublishInFlightUnknown,
    AlreadyCommitted,
}

#[derive(Debug, Default)]
pub(crate) struct SavePublishGate {
    phase: AtomicU8,
}

impl SavePublishGate {
    pub(crate) fn new() -> Self {
        Self {
            phase: AtomicU8::new(SavePhase::Preparing as u8),
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.phase.load(Ordering::Acquire) == SavePhase::Cancelled as u8
    }

    /// Atomically transitions `Preparing -> Publishing` right before `MoveFileExW`. Returns
    /// `false` if shutdown already cancelled this save before publication.
    pub(crate) fn begin_publish(&self) -> bool {
        self.phase
            .compare_exchange(
                SavePhase::Preparing as u8,
                SavePhase::Publishing as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Records that the atomic replace succeeded on disk.
    pub(crate) fn mark_committed(&self) {
        self.phase
            .store(SavePhase::Committed as u8, Ordering::Release);
    }

    /// Records that the save ended without replacing the target file.
    pub(crate) fn mark_failed(&self) {
        self.phase.store(SavePhase::Failed as u8, Ordering::Release);
    }

    /// Called by shutdown on timeout: atomically cancels if still `Preparing`, reports
    /// `PublishInFlightUnknown` if `Publishing`, or `AlreadyCommitted` if the replace succeeded.
    pub(crate) fn cancel_on_timeout(&self) -> SaveCancelResult {
        match self.phase.compare_exchange(
            SavePhase::Preparing as u8,
            SavePhase::Cancelled as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => SaveCancelResult::CancelledBeforePublish,
            Err(v) if v == SavePhase::Publishing as u8 => SaveCancelResult::PublishInFlightUnknown,
            Err(v) if v == SavePhase::Committed as u8 => SaveCancelResult::AlreadyCommitted,
            Err(_) => SaveCancelResult::CancelledBeforePublish,
        }
    }
}

struct AtomicWriteOutcome {
    committed: bool,
    moved_aside: Option<PathBuf>,
}

/// Removes an exclusively created temp file on drop unless disarmed after a successful replace.
struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Atomically writes `bytes` to `target`: creates an exclusive sibling `.tmp` file, writes all
/// bytes, flushes with `sync_all()`, and replaces `target` via `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`.
pub fn atomic_write(target: &Path, bytes: &[u8]) -> Result<(), Error> {
    let _ = atomic_write_cancellable(
        target,
        bytes,
        None,
        None,
        false,
        #[cfg(any(test, feature = "test-hooks"))]
        None,
        #[cfg(any(test, feature = "test-hooks"))]
        None,
        #[cfg(any(test, feature = "test-hooks"))]
        None,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn atomic_write_cancellable(
    target: &Path,
    bytes: &[u8],
    gate: Option<&SavePublishGate>,
    backup_before_replace: Option<&str>,
    create_only: bool,
    #[cfg(any(test, feature = "test-hooks"))] before_publish: Option<&dyn Fn(&Path)>,
    #[cfg(any(test, feature = "test-hooks"))] during_publish: Option<&dyn Fn(&Path)>,
    #[cfg(any(test, feature = "test-hooks"))] after_publish: Option<&dyn Fn(&Path)>,
) -> Result<AtomicWriteOutcome, Error> {
    atomic_write_with_seq_and_gate(
        target,
        bytes,
        false,
        MAX_ATOMIC_TMP_ATTEMPTS,
        || ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed),
        gate,
        backup_before_replace,
        create_only,
        #[cfg(any(test, feature = "test-hooks"))]
        before_publish,
        #[cfg(any(test, feature = "test-hooks"))]
        during_publish,
        #[cfg(any(test, feature = "test-hooks"))]
        after_publish,
    )
}

#[cfg(test)]
fn atomic_write_with_seq<F>(
    target: &Path,
    bytes: &[u8],
    abort_mid_write: bool,
    max_attempts: usize,
    next_seq: F,
) -> Result<(), Error>
where
    F: FnMut() -> u64,
{
    let _ = atomic_write_with_seq_and_gate(
        target,
        bytes,
        abort_mid_write,
        max_attempts,
        next_seq,
        None,
        None,
        false,
        None,
        None,
        None,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn atomic_write_with_seq_and_gate<F>(
    target: &Path,
    bytes: &[u8],
    abort_mid_write: bool,
    max_attempts: usize,
    mut next_seq: F,
    gate: Option<&SavePublishGate>,
    backup_before_replace: Option<&str>,
    // Publish with `rename_no_replace`; an existing `target` is left untouched (not an error).
    create_only: bool,
    #[cfg(any(test, feature = "test-hooks"))] before_publish: Option<&dyn Fn(&Path)>,
    #[cfg(any(test, feature = "test-hooks"))] during_publish: Option<&dyn Fn(&Path)>,
    #[cfg(any(test, feature = "test-hooks"))] after_publish: Option<&dyn Fn(&Path)>,
) -> Result<AtomicWriteOutcome, Error>
where
    F: FnMut() -> u64,
{
    if gate.is_some_and(SavePublishGate::is_cancelled) {
        return Err(Error::Cancelled);
    }
    // Defense-in-depth: never replace a non-regular path (e.g. a directory or symlink).
    match fs::symlink_metadata(target) {
        Ok(meta) if !meta.file_type().is_file() => {
            if let Some(g) = gate {
                g.mark_failed();
            }
            return Err(Error::Config(format!(
                "config target '{}' is not a regular file",
                target.display()
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            if let Some(g) = gate {
                g.mark_failed();
            }
            return Err(Error::io(
                "stat_config_target",
                target.to_string_lossy().into_owned(),
                e.raw_os_error().unwrap_or(1) as u32,
            ));
        }
    }

    let parent = target.parent().ok_or_else(|| {
        Error::Config(format!(
            "config path '{}' has no parent directory",
            target.display()
        ))
    })?;
    fs::create_dir_all(parent).map_err(|e| {
        Error::io(
            "create_config_dir",
            parent.to_string_lossy().into_owned(),
            e.raw_os_error().unwrap_or(1) as u32,
        )
    })?;

    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    let pid = std::process::id();

    let mut created: Option<(fs::File, PathBuf, TempFileGuard)> = None;
    let mut last_collision_path: Option<PathBuf> = None;
    for _ in 0..max_attempts.max(1) {
        let seq = next_seq();
        let tmp_path = parent.join(format!("{file_name}.{pid}.{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(f) => {
                // Register cleanup ONLY after exclusive creation succeeds.
                let guard = TempFileGuard::new(tmp_path.clone());
                created = Some((f, tmp_path, guard));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_collision_path = Some(tmp_path);
                continue;
            }
            Err(e) => {
                return Err(Error::io(
                    "create_temp_config",
                    tmp_path.to_string_lossy().into_owned(),
                    e.raw_os_error().unwrap_or(1) as u32,
                ));
            }
        }
    }

    let Some((mut f, tmp_path, mut guard)) = created else {
        let collision = last_collision_path
            .as_deref()
            .unwrap_or(target)
            .to_string_lossy()
            .into_owned();
        return Err(Error::io("create_temp_config", collision, 80));
    };

    if abort_mid_write {
        let half = bytes.len() / 2;
        let _ = f.write_all(&bytes[..half]);
        let _ = f.flush();
        // Keep the half-written `.tmp` file on disk for the interrupted-write test.
        guard.disarm();
        return Err(Error::Config("simulated interrupted write".into()));
    }

    f.write_all(bytes).map_err(|e| {
        Error::io(
            "write_temp_config",
            tmp_path.to_string_lossy().into_owned(),
            e.raw_os_error().unwrap_or(1) as u32,
        )
    })?;
    f.sync_all().map_err(|e| {
        Error::io(
            "flush_temp_config",
            tmp_path.to_string_lossy().into_owned(),
            e.raw_os_error().unwrap_or(1) as u32,
        )
    })?;
    drop(f);

    let from_w = WidePath::from_os_str(tmp_path.as_os_str())?.extended_cstr()?;
    let to_w = WidePath::from_os_str(target.as_os_str())?.extended_cstr()?;

    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(hook) = before_publish {
        hook(target);
    }

    // Cancellation check immediately before atomic publication: if shutdown already timed out,
    // abort WITHOUT backing up or replacing `target` (`TempFileGuard` cleans up our temp file).
    if let Some(g) = gate
        && !g.begin_publish()
    {
        return Err(Error::Cancelled);
    }

    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(hook) = during_publish {
        hook(target);
    }

    // Back up a corrupt or newer-schema original ONLY here, as part of the commit after the gate
    // allows publication. If moving aside fails, refuse to overwrite `target`.
    let moved_aside = if let Some(suffix) = backup_before_replace {
        match move_bad_file_aside(target, suffix) {
            Some(aside) => Some(aside),
            None => {
                if let Some(g) = gate {
                    g.mark_failed();
                }
                return Ok(AtomicWriteOutcome {
                    committed: false,
                    moved_aside: None,
                });
            }
        }
    } else {
        None
    };

    let rename_res = if create_only {
        qx_win::fs::rename_no_replace(&from_w, &to_w)
    } else {
        qx_win::fs::rename_replace_existing(&from_w, &to_w)
    };
    // ERROR_FILE_EXISTS / ERROR_ALREADY_EXISTS: another writer created `target` first. Keep its
    // bytes; `guard` deletes our temp file on return.
    if create_only
        && rename_res
            .as_ref()
            .is_err_and(|e| matches!(e.code(), 80 | 183))
    {
        if let Some(g) = gate {
            g.mark_failed();
        }
        return Ok(AtomicWriteOutcome {
            committed: false,
            moved_aside,
        });
    }
    let rename_res = rename_res.map_err(|e| {
        Error::io(
            "replace_config",
            target.to_string_lossy().into_owned(),
            e.code(),
        )
    });
    match rename_res {
        Ok(()) => {
            if let Some(g) = gate {
                g.mark_committed();
            }
            guard.disarm();
            #[cfg(any(test, feature = "test-hooks"))]
            if let Some(hook) = after_publish {
                hook(target);
            }
            Ok(AtomicWriteOutcome {
                committed: true,
                moved_aside,
            })
        }
        Err(e) => {
            if let Some(g) = gate {
                g.mark_failed();
            }
            Err(e)
        }
    }
}

/// Moves a corrupt, unreadable, or newer-version regular config file aside without ever
/// overwriting an existing backup file (`rename_no_replace`). Never touches directories/symlinks.
fn move_bad_file_aside(path: &Path, suffix: &str) -> Option<PathBuf> {
    if !fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file()) {
        return None;
    }
    let parent = path.parent()?;
    let file_name = path.file_name()?.to_string_lossy();
    let from_w = WidePath::from_os_str(path.as_os_str())
        .ok()?
        .extended_cstr()
        .ok()?;
    for idx in 0..100u32 {
        let candidate_name = if idx == 0 {
            format!("{file_name}.{suffix}")
        } else {
            format!("{file_name}.{suffix}-{idx}")
        };
        let candidate = parent.join(candidate_name);
        let Ok(to_w) = WidePath::from_os_str(candidate.as_os_str()).and_then(|p| p.extended_cstr())
        else {
            continue;
        };
        if qx_win::fs::rename_no_replace(&from_w, &to_w).is_ok() {
            return Some(candidate);
        }
    }
    None
}

pub(crate) enum FileInspection<T> {
    Missing,
    NotRegularFile {
        warning: String,
    },
    ReadError {
        warning: String,
    },
    Corrupt {
        suffix: String,
        warning: String,
    },
    NewerVersion {
        suffix: String,
        warning: String,
    },
    Parsed {
        value: T,
        warnings: Vec<String>,
        write_protected: bool,
    },
}

/// Non-mutating read & classification of a TOML config/session file: never renames or modifies
/// `path`. Callers decide whether and when to move a corrupt/newer file aside.
fn inspect_toml_file<T: Default>(
    path: &Path,
    label: &str,
    parse_table: fn(&toml::Table, &mut Vec<String>) -> T,
) -> FileInspection<T> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return FileInspection::Missing,
        Ok(meta) if !meta.file_type().is_file() => {
            return FileInspection::NotRegularFile {
                warning: format!(
                    "{label} path '{}' is not a regular file; leaving untouched and using defaults",
                    path.display()
                ),
            };
        }
        Err(e) => {
            return FileInspection::ReadError {
                warning: format!(
                    "could not inspect {label} path '{}': {e}; leaving untouched and using defaults",
                    path.display()
                ),
            };
        }
        Ok(_) => {}
    }

    let raw_bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return FileInspection::Missing,
        Err(e) => {
            // Cancellation (`CancelSynchronousIo`) or any read I/O error is NOT corruption:
            // never move the file aside as `.bad`. Leave it untouched and write-protect it.
            return FileInspection::ReadError {
                warning: format!(
                    "could not read {label} file '{}': {e}; leaving file untouched and using defaults",
                    path.display()
                ),
            };
        }
    };

    let text = match String::from_utf8(raw_bytes) {
        Ok(s) => s,
        Err(e) => {
            return FileInspection::Corrupt {
                suffix: "bad".into(),
                warning: format!(
                    "corrupt {label} file '{}' (invalid UTF-8: {e}); using defaults",
                    path.display()
                ),
            };
        }
    };

    let table: toml::Table = match toml::from_str(&text) {
        Ok(t) => t,
        Err(e) => {
            return FileInspection::Corrupt {
                suffix: "bad".into(),
                warning: format!(
                    "corrupt {label} file '{}' (TOML parse error: {e}); using defaults",
                    path.display()
                ),
            };
        }
    };

    // Validate schema version before reading fields.
    if let Some(ver_val) = table.get("version") {
        match ver_val.as_integer() {
            Some(v) if v >= 1 && v <= i64::from(CONFIG_VERSION) => {}
            Some(v) if v > i64::from(CONFIG_VERSION) => {
                return FileInspection::NewerVersion {
                    suffix: format!("v{v}.bak"),
                    warning: format!(
                        "{label} file '{}' has newer version {v} (supported: {CONFIG_VERSION}); using defaults",
                        path.display()
                    ),
                };
            }
            _ => {
                return FileInspection::Corrupt {
                    suffix: "bad".into(),
                    warning: format!(
                        "{label} file '{}' has invalid `version` field; using defaults",
                        path.display()
                    ),
                };
            }
        }
    }

    let mut warnings = Vec::new();
    let value = parse_table(&table, &mut warnings);
    let has_errors = !warnings.is_empty();
    FileInspection::Parsed {
        value,
        warnings,
        write_protected: has_errors,
    }
}

fn load_toml_file<T: Default>(
    path: &Path,
    label: &str,
    parse_table: fn(&toml::Table, &mut Vec<String>) -> T,
) -> LoadOutcome<T> {
    match inspect_toml_file(path, label, parse_table) {
        FileInspection::Missing => LoadOutcome::missing(),
        FileInspection::NotRegularFile { warning } | FileInspection::ReadError { warning } => {
            LoadOutcome {
                value: T::default(),
                existed: true,
                write_protected: true,
                moved_aside: None,
                warnings: vec![warning],
            }
        }
        FileInspection::Corrupt { suffix, warning } => {
            let moved = move_bad_file_aside(path, &suffix);
            let mut warnings = vec![warning];
            if let Some(ref aside) = moved {
                warnings.push(format!(
                    "moved corrupt {label} file to '{}'",
                    aside.display()
                ));
            }
            LoadOutcome {
                value: T::default(),
                existed: true,
                write_protected: moved.is_none(),
                moved_aside: moved,
                warnings,
            }
        }
        FileInspection::NewerVersion { suffix, warning } => {
            let moved = move_bad_file_aside(path, &suffix);
            let mut warnings = vec![warning];
            if let Some(ref aside) = moved {
                warnings.push(format!(
                    "kept newer-version {label} file at '{}'",
                    aside.display()
                ));
            }
            LoadOutcome {
                value: T::default(),
                existed: true,
                write_protected: moved.is_none(),
                moved_aside: moved,
                warnings,
            }
        }
        FileInspection::Parsed {
            value,
            warnings,
            write_protected,
        } => LoadOutcome {
            value,
            existed: true,
            write_protected,
            moved_aside: None,
            warnings,
        },
    }
}

// =================================================================================================
// Resilient field-by-field parsers (unknown/broken fields fall back to defaults with warning)
// =================================================================================================

fn parse_settings_table(table: &toml::Table, warnings: &mut Vec<String>) -> Settings {
    let mut s = Settings::default();

    for (key, val) in table {
        match key.as_str() {
            "version" => {}
            "log_level" => match val.as_str().and_then(str_to_level) {
                Some(lvl) => s.log_level = lvl,
                None => warnings.push(format!(
                    "settings: invalid `log_level` ({val}); falling back to default"
                )),
            },
            "lang" => match val.as_str().and_then(str_to_lang) {
                Some(l) => s.lang = l,
                None => warnings.push(format!(
                    "settings: invalid `lang` ({val}); falling back to default"
                )),
            },
            "max_cached_hidden_tabs" => match val.as_integer() {
                Some(n)
                    if (MIN_HIDDEN_TAB_CACHE as i64..=MAX_HIDDEN_TAB_CACHE as i64).contains(&n) =>
                {
                    s.max_cached_hidden_tabs = n as usize;
                }
                _ => warnings.push(format!(
                    "settings: invalid `max_cached_hidden_tabs` ({val}); falling back to default"
                )),
            },
            "restore_session" => match val.as_bool() {
                Some(b) => s.restore_session = b,
                None => warnings.push(format!(
                    "settings: invalid `restore_session` ({val}); falling back to default"
                )),
            },
            "folder_sets" => match val.as_array() {
                Some(arr) => {
                    for (idx, item) in arr.iter().take(MAX_FOLDER_SETS).enumerate() {
                        if let Some(fs_item) = parse_folder_set(item, idx, warnings) {
                            s.folder_sets.push(fs_item);
                        }
                    }
                    if arr.len() > MAX_FOLDER_SETS {
                        warnings.push(format!(
                            "settings: `folder_sets` exceeds limit of {MAX_FOLDER_SETS}; extra entries ignored"
                        ));
                    }
                }
                None => warnings.push("settings: `folder_sets` must be an array of tables".into()),
            },
            other => {
                warnings.push(format!("settings: unknown key `{other}` ignored"));
            }
        }
    }

    s
}

fn parse_folder_set(
    val: &toml::Value,
    idx: usize,
    warnings: &mut Vec<String>,
) -> Option<FolderSet> {
    let tbl = match val.as_table() {
        Some(t) => t,
        None => {
            warnings.push(format!("settings: folder_sets[{idx}] is not a table"));
            return None;
        }
    };

    let mut name: Option<String> = None;
    let mut layout = LayoutMode::Four;
    let mut split_x = 0.5f32;
    let mut split_y = 0.5f32;
    let mut panes: Vec<FolderSetPane> = Vec::new();

    for (key, v) in tbl {
        match key.as_str() {
            "name" => match v
                .as_str()
                .filter(|s| is_valid_folder_set_name(s))
                .map(str::trim)
            {
                Some(n) => name = Some(n.to_string()),
                None => warnings.push(format!(
                    "settings: folder_sets[{idx}].name is invalid (empty, too long, or contains control/NUL characters)"
                )),
            },
            "layout" => match v.as_str().and_then(str_to_layout) {
                Some(m) => layout = m,
                None => warnings.push(format!(
                    "settings: folder_sets[{idx}].layout ({v}) is invalid; using default"
                )),
            },
            "split_x" => match value_as_ratio(v) {
                Some(r) => split_x = r,
                None => warnings.push(format!(
                    "settings: folder_sets[{idx}].split_x ({v}) is invalid; using 0.5"
                )),
            },
            "split_y" => match value_as_ratio(v) {
                Some(r) => split_y = r,
                None => warnings.push(format!(
                    "settings: folder_sets[{idx}].split_y ({v}) is invalid; using 0.5"
                )),
            },
            "panes" => match v.as_array() {
                Some(arr) => {
                    for (p_idx, p_val) in arr.iter().take(4).enumerate() {
                        if let Some(p) = parse_folder_set_pane(p_val, idx, p_idx, warnings) {
                            panes.push(p);
                        }
                    }
                }
                None => warnings.push(format!(
                    "settings: folder_sets[{idx}].panes must be an array"
                )),
            },
            other => warnings.push(format!(
                "settings: unknown key `{other}` in folder_sets[{idx}] ignored"
            )),
        }
    }

    let Some(name) = name else {
        warnings.push(format!(
            "settings: skipping folder_sets[{idx}] without valid name"
        ));
        return None;
    };
    if panes.is_empty() {
        warnings.push(format!(
            "settings: skipping folder_sets[{idx}] ('{name}') with no valid panes"
        ));
        return None;
    }

    Some(FolderSet {
        name,
        layout,
        split_x,
        split_y,
        panes,
    })
}

fn parse_folder_set_pane(
    val: &toml::Value,
    set_idx: usize,
    pane_idx: usize,
    warnings: &mut Vec<String>,
) -> Option<FolderSetPane> {
    let tbl = match val.as_table() {
        Some(t) => t,
        None => {
            warnings.push(format!(
                "settings: folder_sets[{set_idx}].panes[{pane_idx}] is not a table"
            ));
            return None;
        }
    };
    let mut tabs = Vec::new();
    let mut active_tab = 0usize;

    for (key, v) in tbl {
        match key.as_str() {
            "active_tab" => match v.as_integer().and_then(|n| usize::try_from(n).ok()) {
                Some(i) => active_tab = i,
                None => warnings.push(format!(
                    "settings: folder_sets[{set_idx}].panes[{pane_idx}].active_tab invalid"
                )),
            },
            "tabs" => match v.as_array() {
                Some(arr) => {
                    for (t_idx, tv) in arr.iter().enumerate() {
                        match decode_wide_path(tv) {
                            Ok(p) => tabs.push(p),
                            Err(e) => warnings.push(format!(
                                "settings: folder_sets[{set_idx}].panes[{pane_idx}].tabs[{t_idx}]: {e}"
                            )),
                        }
                    }
                }
                None => warnings.push(format!(
                    "settings: folder_sets[{set_idx}].panes[{pane_idx}].tabs must be an array"
                )),
            },
            other => warnings.push(format!(
                "settings: unknown key `{other}` in folder_sets[{set_idx}].panes[{pane_idx}]"
            )),
        }
    }

    if tabs.is_empty() {
        warnings.push(format!(
            "settings: folder_sets[{set_idx}].panes[{pane_idx}] has no valid tabs"
        ));
        return None;
    }
    let active_tab = active_tab.min(tabs.len() - 1);
    Some(FolderSetPane { tabs, active_tab })
}

fn parse_session_table(table: &toml::Table, warnings: &mut Vec<String>) -> SessionState {
    let mut s = SessionState::default();

    for (key, val) in table {
        match key.as_str() {
            "version" => {}
            "layout" => match val.as_str().and_then(str_to_layout) {
                Some(m) => s.layout = m,
                None => warnings.push(format!(
                    "session: invalid `layout` ({val}); falling back to default"
                )),
            },
            "split_x" => match value_as_ratio(val) {
                Some(r) => s.split_x = r,
                None => warnings.push(format!(
                    "session: invalid `split_x` ({val}); falling back to 0.5"
                )),
            },
            "split_y" => match value_as_ratio(val) {
                Some(r) => s.split_y = r,
                None => warnings.push(format!(
                    "session: invalid `split_y` ({val}); falling back to 0.5"
                )),
            },
            "active_pane" => match val.as_integer().and_then(|n| usize::try_from(n).ok()) {
                Some(i) => s.active_pane = i,
                None => warnings.push(format!(
                    "session: invalid `active_pane` ({val}); falling back to 0"
                )),
            },
            "window" => {
                s.window = parse_window_bounds(val, warnings);
            }
            "panes" => match val.as_array() {
                Some(arr) => {
                    for (p_idx, p_val) in arr.iter().take(4).enumerate() {
                        if let Some(p) = parse_session_pane(p_val, p_idx, warnings) {
                            s.panes.push(p);
                        }
                    }
                }
                None => warnings.push("session: `panes` must be an array".into()),
            },
            other => {
                warnings.push(format!("session: unknown key `{other}` ignored"));
            }
        }
    }

    if !s.panes.is_empty() {
        s.active_pane = s.active_pane.min(s.panes.len() - 1);
    } else {
        s.active_pane = 0;
    }

    s
}

fn parse_window_bounds(val: &toml::Value, warnings: &mut Vec<String>) -> Option<WindowBounds> {
    let tbl = match val.as_table() {
        Some(t) => t,
        None => {
            warnings.push("session: `window` must be a table".into());
            return None;
        }
    };
    let mut left = None;
    let mut top = None;
    let mut width = None;
    let mut height = None;
    let mut maximized = false;

    for (key, v) in tbl {
        match key.as_str() {
            "left" => left = v.as_integer().and_then(|n| i32::try_from(n).ok()),
            "top" => top = v.as_integer().and_then(|n| i32::try_from(n).ok()),
            "width" => width = v.as_integer().and_then(|n| i32::try_from(n).ok()),
            "height" => height = v.as_integer().and_then(|n| i32::try_from(n).ok()),
            "maximized" => match v.as_bool() {
                Some(b) => maximized = b,
                None => warnings.push("session: window.maximized must be boolean".into()),
            },
            other => warnings.push(format!("session: unknown key `{other}` in `window`")),
        }
    }

    match (left, top, width, height) {
        (Some(l), Some(t), Some(w), Some(h)) if w >= 200 && h >= 150 => Some(WindowBounds {
            left: l,
            top: t,
            width: w,
            height: h,
            maximized,
        }),
        _ => {
            warnings.push("session: incomplete or invalid `window` bounds ignored".into());
            None
        }
    }
}

fn parse_session_pane(
    val: &toml::Value,
    pane_idx: usize,
    warnings: &mut Vec<String>,
) -> Option<SessionPane> {
    let tbl = match val.as_table() {
        Some(t) => t,
        None => {
            warnings.push(format!("session: panes[{pane_idx}] is not a table"));
            return None;
        }
    };
    let mut tabs = Vec::new();
    let mut active_tab = 0usize;
    let mut columns = ColumnWidths::default();

    for (key, v) in tbl {
        match key.as_str() {
            "active_tab" => match v.as_integer().and_then(|n| usize::try_from(n).ok()) {
                Some(i) => active_tab = i,
                None => warnings.push(format!("session: panes[{pane_idx}].active_tab invalid")),
            },
            "columns" => {
                columns = parse_column_widths(v, pane_idx, warnings);
            }
            "tabs" => match v.as_array() {
                Some(arr) => {
                    for (t_idx, tv) in arr.iter().enumerate() {
                        if let Some(tab) = parse_session_tab(tv, pane_idx, t_idx, warnings) {
                            tabs.push(tab);
                        }
                    }
                }
                None => warnings.push(format!("session: panes[{pane_idx}].tabs must be an array")),
            },
            other => warnings.push(format!(
                "session: unknown key `{other}` in panes[{pane_idx}]"
            )),
        }
    }

    if tabs.is_empty() {
        warnings.push(format!("session: panes[{pane_idx}] has no valid tabs"));
        return None;
    }
    let active_tab = active_tab.min(tabs.len() - 1);
    Some(SessionPane {
        tabs,
        active_tab,
        columns,
    })
}

fn parse_column_widths(
    val: &toml::Value,
    pane_idx: usize,
    warnings: &mut Vec<String>,
) -> ColumnWidths {
    let mut cols = ColumnWidths::default();
    let Some(tbl) = val.as_table() else {
        warnings.push(format!(
            "session: panes[{pane_idx}].columns must be a table"
        ));
        return cols;
    };
    for (key, v) in tbl {
        let parsed = v
            .as_integer()
            .and_then(|n| u16::try_from(n).ok())
            .filter(|&w| (MIN_COL_WIDTH..=MAX_COL_WIDTH).contains(&w));
        match key.as_str() {
            "size" => match parsed {
                Some(w) => cols.size = w,
                None => warnings.push(format!(
                    "session: panes[{pane_idx}].columns.size ({v}) out of range"
                )),
            },
            "modified" => match parsed {
                Some(w) => cols.modified = w,
                None => warnings.push(format!(
                    "session: panes[{pane_idx}].columns.modified ({v}) out of range"
                )),
            },
            "type" => match parsed {
                Some(w) => cols.kind = w,
                None => warnings.push(format!(
                    "session: panes[{pane_idx}].columns.type ({v}) out of range"
                )),
            },
            other => warnings.push(format!(
                "session: unknown key `{other}` in panes[{pane_idx}].columns"
            )),
        }
    }
    cols
}

fn parse_session_tab(
    val: &toml::Value,
    pane_idx: usize,
    tab_idx: usize,
    warnings: &mut Vec<String>,
) -> Option<SessionTab> {
    let tbl = match val.as_table() {
        Some(t) => t,
        None => {
            warnings.push(format!(
                "session: panes[{pane_idx}].tabs[{tab_idx}] is not a table"
            ));
            return None;
        }
    };
    let mut path: Option<WidePath> = None;
    let mut sort = SortSpec::default();

    for (key, v) in tbl {
        match key.as_str() {
            "path" => match decode_wide_path(v) {
                Ok(p) => path = Some(p),
                Err(e) => warnings.push(format!(
                    "session: panes[{pane_idx}].tabs[{tab_idx}].path: {e}"
                )),
            },
            "sort_column" => match v.as_str().and_then(str_to_sort_col) {
                Some(col) => sort.column = col,
                None => warnings.push(format!(
                    "session: panes[{pane_idx}].tabs[{tab_idx}].sort_column ({v}) invalid"
                )),
            },
            "sort_descending" => match v.as_bool() {
                Some(d) => sort.descending = d,
                None => warnings.push(format!(
                    "session: panes[{pane_idx}].tabs[{tab_idx}].sort_descending ({v}) invalid"
                )),
            },
            other => warnings.push(format!(
                "session: unknown key `{other}` in panes[{pane_idx}].tabs[{tab_idx}]"
            )),
        }
    }

    let path = path?;
    Some(SessionTab { path, sort })
}

// =================================================================================================
// Enum string mappings & numeric clamping helpers
// =================================================================================================

fn clamp_ratio(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO)
    } else {
        0.5
    }
}

fn value_as_ratio(v: &toml::Value) -> Option<f32> {
    let f = v.as_float().or_else(|| v.as_integer().map(|n| n as f64))?;
    if !f.is_finite() {
        return None;
    }
    let f32_val = f as f32;
    if (MIN_SPLIT_RATIO..=MAX_SPLIT_RATIO).contains(&f32_val) {
        Some(f32_val)
    } else {
        None
    }
}

fn level_to_str(level: LevelFilter) -> &'static str {
    match level {
        LevelFilter::Off => "off",
        LevelFilter::Error => "error",
        LevelFilter::Warn => "warn",
        LevelFilter::Info => "info",
        LevelFilter::Debug => "debug",
        LevelFilter::Trace => "trace",
    }
}

fn str_to_level(s: &str) -> Option<LevelFilter> {
    match s.trim().to_ascii_lowercase().as_str() {
        "off" => Some(LevelFilter::Off),
        "error" => Some(LevelFilter::Error),
        "warn" => Some(LevelFilter::Warn),
        "info" => Some(LevelFilter::Info),
        "debug" => Some(LevelFilter::Debug),
        "trace" => Some(LevelFilter::Trace),
        _ => None,
    }
}

fn lang_to_str(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "en",
        Lang::Ko => "ko",
    }
}

fn str_to_lang(s: &str) -> Option<Lang> {
    match s.trim().to_ascii_lowercase().as_str() {
        "en" | "english" => Some(Lang::En),
        "ko" | "korean" => Some(Lang::Ko),
        _ => None,
    }
}

fn layout_to_str(mode: LayoutMode) -> &'static str {
    match mode {
        LayoutMode::Single => "single",
        LayoutMode::TwoSideBySide => "two_side_by_side",
        LayoutMode::TwoStacked => "two_stacked",
        LayoutMode::Three => "three",
        LayoutMode::Four => "four",
    }
}

fn str_to_layout(s: &str) -> Option<LayoutMode> {
    match s.trim().to_ascii_lowercase().as_str() {
        "single" | "1" => Some(LayoutMode::Single),
        "two_side_by_side" | "2h" | "2" => Some(LayoutMode::TwoSideBySide),
        "two_stacked" | "2v" => Some(LayoutMode::TwoStacked),
        "three" | "3" => Some(LayoutMode::Three),
        "four" | "quad" | "4" => Some(LayoutMode::Four),
        _ => None,
    }
}

fn sort_col_to_str(col: SortColumn) -> &'static str {
    match col {
        SortColumn::Name => "name",
        SortColumn::Size => "size",
        SortColumn::Modified => "modified",
        SortColumn::Type => "type",
    }
}

fn str_to_sort_col(s: &str) -> Option<SortColumn> {
    match s.trim().to_ascii_lowercase().as_str() {
        "name" => Some(SortColumn::Name),
        "size" => Some(SortColumn::Size),
        "modified" => Some(SortColumn::Modified),
        "type" => Some(SortColumn::Type),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("qx-cfg-{tag}-{}-{nanos}-{seq}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn settings_round_trip_with_folder_sets() {
        let dir = TempDir::new("settings-rt");
        let path = dir.0.join("settings.toml");

        let mut settings = Settings {
            log_level: LevelFilter::Debug,
            lang: Lang::Ko,
            max_cached_hidden_tabs: 48,
            restore_session: false,
            folder_sets: Vec::new(),
        };
        assert!(settings.upsert_folder_set(FolderSet {
            name: "Work".into(),
            layout: LayoutMode::TwoSideBySide,
            split_x: 0.35,
            split_y: 0.5,
            panes: vec![
                FolderSetPane {
                    tabs: vec![
                        WidePath::from_str_path("C:\\Projects\\한글폴더").unwrap(),
                        WidePath::from_str_path("C:\\Temp").unwrap(),
                    ],
                    active_tab: 1,
                },
                FolderSetPane {
                    tabs: vec![WidePath::from_str_path("\\\\nas\\share\\docs").unwrap()],
                    active_tab: 0,
                },
            ],
        }));

        settings.save(&path).unwrap();
        let loaded = Settings::load(&path);
        assert!(loaded.existed);
        assert!(!loaded.write_protected);
        assert!(loaded.moved_aside.is_none());
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert_eq!(loaded.value, settings);
    }

    #[test]
    fn session_round_trip_panes_tabs_paths_sort_and_columns() {
        let dir = TempDir::new("session-rt");
        let path = dir.0.join("session.toml");

        let session = SessionState {
            layout: LayoutMode::Three,
            split_x: 0.4,
            split_y: 0.65,
            active_pane: 1,
            window: Some(WindowBounds {
                left: 100,
                top: 80,
                width: 1440,
                height: 900,
                maximized: true,
            }),
            panes: vec![
                SessionPane {
                    tabs: vec![
                        SessionTab {
                            path: WidePath::from_str_path("C:\\Alpha").unwrap(),
                            sort: SortSpec {
                                column: SortColumn::Size,
                                descending: true,
                            },
                        },
                        SessionTab {
                            path: WidePath::from_str_path("C:\\Beta\\보고서").unwrap(),
                            sort: SortSpec {
                                column: SortColumn::Modified,
                                descending: false,
                            },
                        },
                    ],
                    active_tab: 1,
                    columns: ColumnWidths {
                        size: 120,
                        modified: 160,
                        kind: 140,
                    },
                },
                SessionPane {
                    tabs: vec![SessionTab {
                        path: WidePath::from_str_path("\\\\server\\share\\folder").unwrap(),
                        sort: SortSpec {
                            column: SortColumn::Type,
                            descending: true,
                        },
                    }],
                    active_tab: 0,
                    columns: ColumnWidths {
                        size: 80,
                        modified: 110,
                        kind: 180,
                    },
                },
                SessionPane {
                    tabs: vec![SessionTab {
                        path: WidePath::from_str_path("C:\\").unwrap(),
                        sort: SortSpec::default(),
                    }],
                    active_tab: 0,
                    columns: ColumnWidths::default(),
                },
            ],
        };

        session.save(&path).unwrap();
        let loaded = SessionState::load(&path);
        assert!(loaded.existed);
        assert!(!loaded.write_protected);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert_eq!(loaded.value, session);
    }

    /// §7 lossless UTF-16 test: lone high surrogate, lone low surrogate, reversed surrogate pair,
    /// and normal Korean text must round-trip identical code unit for code unit.
    #[test]
    fn lossless_utf16_paths_round_trip_surrogates_and_korean() {
        let dir = TempDir::new("surrogates");
        let path = dir.0.join("session.toml");

        let make_path = |extra: &[u16]| -> WidePath {
            let mut raw: Vec<u16> = "C:\\qx_test\\".encode_utf16().collect();
            raw.extend_from_slice(extra);
            WidePath::from_utf16(&raw).unwrap()
        };

        let lone_high = make_path(&[b'h' as u16, 0xD800, b'x' as u16]);
        let lone_low = make_path(&[b'l' as u16, 0xDC00, b'y' as u16]);
        let reversed_pair = make_path(&[0xDC00, 0xD800]);
        let korean = WidePath::from_str_path("C:\\문서\\보고서 2026 최종").unwrap();

        // Valid UTF-16 must serialize as plain TOML string; unpaired surrogates as { utf16 = "..." }.
        assert!(encode_wide_path(&korean).is_str());
        for bad in [&lone_high, &lone_low, &reversed_pair] {
            let encoded = encode_wide_path(bad);
            assert!(
                encoded.as_table().and_then(|t| t.get("utf16")).is_some(),
                "expected {{ utf16 = ... }} table for surrogate path"
            );
        }

        let session = SessionState {
            layout: LayoutMode::Single,
            split_x: 0.5,
            split_y: 0.5,
            active_pane: 0,
            window: None,
            panes: vec![SessionPane {
                tabs: vec![
                    SessionTab {
                        path: lone_high.clone(),
                        sort: SortSpec::default(),
                    },
                    SessionTab {
                        path: lone_low.clone(),
                        sort: SortSpec::default(),
                    },
                    SessionTab {
                        path: reversed_pair.clone(),
                        sort: SortSpec::default(),
                    },
                    SessionTab {
                        path: korean.clone(),
                        sort: SortSpec::default(),
                    },
                ],
                active_tab: 0,
                columns: ColumnWidths::default(),
            }],
        };

        session.save(&path).unwrap();
        let loaded = SessionState::load(&path);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let tabs = &loaded.value.panes[0].tabs;
        assert_eq!(tabs.len(), 4);
        assert_eq!(tabs[0].path.extended_utf16(), lone_high.extended_utf16());
        assert_eq!(tabs[1].path.extended_utf16(), lone_low.extended_utf16());
        assert_eq!(
            tabs[2].path.extended_utf16(),
            reversed_pair.extended_utf16()
        );
        assert_eq!(tabs[3].path.extended_utf16(), korean.extended_utf16());
    }

    #[test]
    fn corrupt_and_newer_version_files_fall_back_and_keep_bad_file_aside() {
        let dir = TempDir::new("corrupt");

        // 1. Corrupt TOML
        let corrupt_path = dir.0.join("settings.toml");
        let garbage = "version = 1\n[[[not valid toml";
        fs::write(&corrupt_path, garbage).unwrap();
        let outcome = Settings::load(&corrupt_path);
        assert!(outcome.existed);
        assert_eq!(outcome.value, Settings::default());
        assert!(!outcome.warnings.is_empty());
        let aside = outcome
            .moved_aside
            .expect("corrupt file should be moved aside");
        assert!(aside.is_file());
        assert!(!corrupt_path.exists());
        assert_eq!(fs::read_to_string(&aside).unwrap(), garbage);

        // 2. Newer schema version
        let newer_path = dir.0.join("session.toml");
        let newer_body = "version = 99\nlayout = \"single\"\n";
        fs::write(&newer_path, newer_body).unwrap();
        let s_out = SessionState::load(&newer_path);
        assert!(s_out.existed);
        assert_eq!(s_out.value, SessionState::default());
        assert!(!s_out.warnings.is_empty());
        let aside_v = s_out
            .moved_aside
            .expect("newer-version file should be kept aside");
        assert!(aside_v.is_file());
        assert_eq!(fs::read_to_string(&aside_v).unwrap(), newer_body);

        // 3. Invalid UTF-8 bytes
        let bin_path = dir.0.join("bin_settings.toml");
        fs::write(&bin_path, [0xFFu8, 0xFE, 0x00, 0x01]).unwrap();
        let b_out = Settings::load(&bin_path);
        assert_eq!(b_out.value, Settings::default());
        assert!(b_out.moved_aside.is_some());
        assert!(!b_out.warnings.is_empty());
    }

    #[test]
    fn partial_broken_fields_fall_back_and_write_protect_file() {
        let dir = TempDir::new("partial");
        let path = dir.0.join("settings.toml");
        fs::write(
            &path,
            "version = 1\nlang = \"ko\"\nlog_level = \"bogus\"\nunknown_flag = 123\n",
        )
        .unwrap();

        let outcome = Settings::load(&path);
        assert!(outcome.existed);
        assert!(outcome.write_protected);
        assert!(outcome.moved_aside.is_none());
        assert_eq!(outcome.value.lang, Lang::Ko);
        assert_eq!(outcome.value.log_level, LevelFilter::Warn);
        assert!(outcome.warnings.len() >= 2);
        // Original file stays untouched in place.
        assert!(path.is_file());
    }

    #[test]
    fn interrupted_write_leaves_old_file_byte_identical() {
        let dir = TempDir::new("interrupted");
        let path = dir.0.join("settings.toml");

        let original = Settings {
            log_level: LevelFilter::Info,
            lang: Lang::Ko,
            max_cached_hidden_tabs: 16,
            restore_session: true,
            folder_sets: Vec::new(),
        };
        original.save(&path).unwrap();
        let original_bytes = fs::read(&path).unwrap();

        let replacement = Settings {
            log_level: LevelFilter::Trace,
            lang: Lang::En,
            max_cached_hidden_tabs: 64,
            restore_session: false,
            folder_sets: Vec::new(),
        };
        let replacement_toml = replacement.to_toml_string().unwrap();

        // Simulate crash mid-write before the atomic rename runs.
        let err = atomic_write_with_seq(&path, replacement_toml.as_bytes(), true, 1, || {
            ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        });
        assert!(err.is_err());

        // Old file must still be byte-identical and parse back cleanly to `original`.
        assert_eq!(fs::read(&path).unwrap(), original_bytes);
        let reloaded = Settings::load(&path);
        assert!(reloaded.warnings.is_empty());
        assert_eq!(reloaded.value, original);

        // Subsequent normal atomic save succeeds cleanly even with the leftover `.tmp` file.
        replacement.save(&path).unwrap();
        let reloaded2 = Settings::load(&path);
        assert!(reloaded2.warnings.is_empty());
        assert_eq!(reloaded2.value, replacement);
    }

    #[test]
    fn portable_mode_uses_exe_dir_when_settings_toml_present() {
        let dir = TempDir::new("portable");
        let exe_dir = dir.0.join("bin");
        let appdata = dir.0.join("roaming");
        let local = dir.0.join("local");
        fs::create_dir_all(&exe_dir).unwrap();

        // Without settings.toml next to exe: standard per-user paths.
        let standard = ConfigPaths::resolve_with(Some(&exe_dir), Some(&appdata), Some(&local));
        assert!(!standard.portable);
        assert_eq!(
            standard.settings_path,
            appdata.join("quad-explorer").join("settings.toml")
        );
        assert_eq!(
            standard.session_path,
            local.join("quad-explorer").join("session.toml")
        );
        assert_eq!(standard.log_dir, local.join("quad-explorer").join("logs"));

        // With settings.toml next to exe: everything lives beside exe.
        fs::write(exe_dir.join("settings.toml"), "version = 1\n").unwrap();
        let portable = ConfigPaths::resolve_with(Some(&exe_dir), Some(&appdata), Some(&local));
        assert!(portable.portable);
        assert_eq!(portable.settings_path, exe_dir.join("settings.toml"));
        assert_eq!(portable.session_path, exe_dir.join("session.toml"));
        assert_eq!(portable.log_dir, exe_dir.join("logs"));
    }

    #[test]
    fn folder_set_upsert_replace_and_delete() {
        let mut s = Settings::default();
        let p1 = WidePath::from_str_path("C:\\One").unwrap();
        let p2 = WidePath::from_str_path("C:\\Two").unwrap();

        assert!(s.upsert_folder_set(FolderSet {
            name: "Dev".into(),
            layout: LayoutMode::Single,
            split_x: 0.5,
            split_y: 0.5,
            panes: vec![FolderSetPane {
                tabs: vec![p1.clone()],
                active_tab: 0,
            }],
        }));
        assert_eq!(s.folder_sets.len(), 1);

        // Case-insensitive replace updates existing entry.
        assert!(s.upsert_folder_set(FolderSet {
            name: "dev".into(),
            layout: LayoutMode::TwoSideBySide,
            split_x: 0.6,
            split_y: 0.5,
            panes: vec![
                FolderSetPane {
                    tabs: vec![p1.clone()],
                    active_tab: 0,
                },
                FolderSetPane {
                    tabs: vec![p2.clone()],
                    active_tab: 0,
                },
            ],
        }));
        assert_eq!(s.folder_sets.len(), 1);
        assert_eq!(
            s.find_folder_set("DEV").unwrap().layout,
            LayoutMode::TwoSideBySide
        );

        assert!(s.delete_folder_set("Dev"));
        assert!(s.folder_sets.is_empty());
        assert!(!s.delete_folder_set("Dev"));
    }

    #[test]
    fn unreadable_locked_file_falls_back_and_write_protects() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = TempDir::new("locked");
        let path = dir.0.join("settings.toml");
        fs::write(&path, "version = 1\nlang = \"ko\"\n").unwrap();

        // Hold an exclusive lock (share_mode = 0) so reading and renaming both fail.
        let _lock = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&path)
            .unwrap();

        let outcome = Settings::load(&path);
        assert!(outcome.existed);
        assert_eq!(outcome.value, Settings::default());
        assert!(outcome.write_protected);
        assert!(outcome.moved_aside.is_none());
        assert!(!outcome.warnings.is_empty());
    }

    #[test]
    fn atomic_write_temp_collision_preserves_existing_temp_and_target() {
        let dir = TempDir::new("tmp-collision");
        let target = dir.0.join("settings.toml");
        let original_target = b"version = 1\nlang = \"en\"\n";
        fs::write(&target, original_target).unwrap();

        let pid = std::process::id();
        let colliding_tmp = dir.0.join(format!("settings.toml.{pid}.9001.tmp"));
        let colliding_bytes = b"pre-existing temp file content must survive";
        fs::write(&colliding_tmp, colliding_bytes).unwrap();

        // Case 1: max_attempts = 1 with colliding seq -> fails WITHOUT deleting either file.
        let err =
            atomic_write_with_seq(&target, b"version = 1\nlang = \"ko\"\n", false, 1, || 9001);
        assert!(err.is_err());
        assert_eq!(
            fs::read(&colliding_tmp).unwrap(),
            colliding_bytes,
            "colliding temp file must survive"
        );
        assert_eq!(
            fs::read(&target).unwrap(),
            original_target,
            "target file must survive on collision failure"
        );

        // Case 2: max_attempts > 1 -> skips colliding name, picks another name, succeeds while
        // preserving the pre-existing colliding temp file intact.
        let mut seq = 9000u64;
        let updated = b"version = 1\nlang = \"ko\"\n";
        atomic_write_with_seq(&target, updated, false, 4, || {
            seq += 1;
            seq
        })
        .unwrap();
        assert_eq!(
            fs::read(&colliding_tmp).unwrap(),
            colliding_bytes,
            "colliding temp file must still survive when retry picks another name"
        );
        assert_eq!(fs::read(&target).unwrap(), updated);
    }

    #[test]
    fn directory_at_config_path_is_untouched_and_write_protected() {
        let dir = TempDir::new("dir-as-cfg");
        let settings_dir = dir.0.join("settings.toml");
        fs::create_dir(&settings_dir).unwrap();
        let sentinel = settings_dir.join("keep.txt");
        fs::write(&sentinel, b"do not rename or delete").unwrap();

        let outcome = Settings::load(&settings_dir);
        assert!(outcome.existed);
        assert!(outcome.write_protected);
        assert!(outcome.moved_aside.is_none());
        assert!(!outcome.warnings.is_empty());
        assert!(settings_dir.is_dir(), "directory must remain untouched");
        assert_eq!(fs::read(&sentinel).unwrap(), b"do not rename or delete");
        assert!(
            !dir.0.join("settings.toml.bad").exists(),
            "directory must never be renamed to .bad"
        );

        // Attempting atomic_write over a directory must also fail without touching it.
        assert!(Settings::default().save(&settings_dir).is_err());
        assert!(settings_dir.is_dir());
        assert_eq!(fs::read(&sentinel).unwrap(), b"do not rename or delete");
    }

    #[test]
    fn folder_set_with_nul_or_control_chars_rejected_while_siblings_load() {
        let dir = TempDir::new("nul-fset");
        let path = dir.0.join("settings.toml");
        let raw = r#"version = 1

[[folder_sets]]
name = "Good Before"
layout = "single"
panes = [{ active_tab = 0, tabs = ["C:\\"] }]

[[folder_sets]]
name = "Bad\u0000Nul"
layout = "single"
panes = [{ active_tab = 0, tabs = ["C:\\"] }]

[[folder_sets]]
name = "Bad\tTab"
layout = "single"
panes = [{ active_tab = 0, tabs = ["C:\\"] }]

[[folder_sets]]
name = "Bad\nNewline"
layout = "single"
panes = [{ active_tab = 0, tabs = ["C:\\"] }]

[[folder_sets]]
name = "Good After"
layout = "single"
panes = [{ active_tab = 0, tabs = ["C:\\"] }]
"#;
        fs::write(&path, raw).unwrap();

        let outcome = Settings::load(&path);
        assert!(outcome.existed);
        assert!(
            outcome.write_protected,
            "file with invalid folder set must be write-protected"
        );
        assert!(outcome.moved_aside.is_none());
        assert!(!outcome.warnings.is_empty());
        let names: Vec<&str> = outcome
            .value
            .folder_sets
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, vec!["Good Before", "Good After"]);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            raw,
            "original settings.toml must remain untouched"
        );

        // Runtime upsert must also reject embedded NUL and control characters.
        let mut s = Settings::default();
        let pane = vec![FolderSetPane {
            tabs: vec![WidePath::from_str_path("C:\\").unwrap()],
            active_tab: 0,
        }];
        for bad in ["Bad\0Nul", "Bad\tTab", "Bad\r\nLine", "   ", ""] {
            assert!(!s.upsert_folder_set(FolderSet {
                name: bad.into(),
                layout: LayoutMode::Single,
                split_x: 0.5,
                split_y: 0.5,
                panes: pane.clone(),
            }));
        }
        assert!(s.folder_sets.is_empty());
    }

    #[test]
    fn session_save_checked_preserves_newer_and_write_protected_files() {
        let dir = TempDir::new("save-checked");
        let path = dir.0.join("session.toml");

        // 1. Newer-version session file: original bytes must survive in .v99.bak.
        let newer_bytes = "version = 99\nfuture_field = \"keep-me\"\n";
        fs::write(&path, newer_bytes).unwrap();
        let current = SessionState {
            layout: LayoutMode::Single,
            ..SessionState::default()
        };
        let outcome = current.save_checked(&path).unwrap();
        match outcome {
            SessionSaveOutcome::Saved {
                moved_aside: Some(aside),
                warnings,
            } => {
                assert!(!warnings.is_empty());
                assert_eq!(fs::read_to_string(&aside).unwrap(), newer_bytes);
            }
            other => panic!("expected Saved with moved_aside, got {other:?}"),
        }
        assert_eq!(SessionState::load(&path).value.layout, LayoutMode::Single);

        // 2. Write-protected (partial field error) session file: must not be overwritten.
        let partial_bytes = "version = 1\nlayout = \"bogus_mode\"\n";
        fs::write(&path, partial_bytes).unwrap();
        let outcome2 = current.save_checked(&path).unwrap();
        assert!(matches!(
            outcome2,
            SessionSaveOutcome::SkippedWriteProtected { .. }
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), partial_bytes);
    }

    #[test]
    fn read_error_never_moves_valid_file_aside_even_when_delete_share_allows_rename() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = TempDir::new("read-err-keep");
        let path = dir.0.join("settings.toml");
        let valid_body = "version = 1\nlang = \"ko\"\n";
        fs::write(&path, valid_body).unwrap();

        // FILE_SHARE_DELETE (0x4) ONLY: reading fails with ERROR_SHARING_VIOLATION, while a buggy
        // `move_bad_file_aside` WOULD have succeeded in renaming this valid file to `.bad`!
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0x4)
            .open(&path)
            .unwrap();

        let outcome = Settings::load(&path);
        drop(lock);

        assert!(outcome.existed);
        assert!(outcome.write_protected);
        assert!(outcome.moved_aside.is_none());
        assert!(!outcome.warnings.is_empty());
        assert!(
            path.is_file(),
            "valid file must never be renamed on read error"
        );
        assert!(!dir.0.join("settings.toml.bad").exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), valid_body);
    }
}

//! Normalized absolute UTF-16 paths with Win32 extended-length (`\\?\`) support.
//!
//! Paths remain UTF-16 end-to-end (OS -> `WidePath` -> Win32/GDI) so unpaired surrogates
//! permitted by NTFS are preserved without lossy UTF-8 round-trips.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use qx_win::WideCString;

use crate::Error;

const BACKSLASH: u16 = b'\\' as u16;
const SLASH: u16 = b'/' as u16;
const COLON: u16 = b':' as u16;
const QUESTION: u16 = b'?' as u16;

/// `\\?\`
const EXT_PREFIX: [u16; 4] = [BACKSLASH, BACKSLASH, QUESTION, BACKSLASH];
/// `\\?\UNC\`
const EXT_UNC_PREFIX: [u16; 8] = [
    BACKSLASH,
    BACKSLASH,
    QUESTION,
    BACKSLASH,
    b'U' as u16,
    b'N' as u16,
    b'C' as u16,
    BACKSLASH,
];

/// An absolute, normalized UTF-16 path (no trailing NUL stored internally).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WidePath {
    /// Display/canonical form without `\\?\` prefix unless the path was already extended verbatim
    /// with components that require `\\?\` (e.g. trailing dot/space).
    /// Always stores the extended Win32 form (`\\?\C:\...` or `\\?\UNC\server\share\...`).
    extended: Vec<u16>,
}

impl WidePath {
    /// Normalizes a UTF-16 path string (relative, local, UNC, or already `\\?\...`) into a `WidePath`.
    pub fn from_utf16(raw: &[u16]) -> Result<Self, Error> {
        let trimmed_len = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
        let slice = &raw[..trimmed_len];
        if slice.is_empty() {
            return Err(Error::io("normalize_path", "", 123));
        }

        // Preserve already-extended verbatim paths (`\\?\...`) without running `GetFullPathNameW`
        // so trailing spaces/dots stay intact (docs/architecture.md §2.5).
        if slice.starts_with(&EXT_PREFIX) {
            return Ok(Self {
                extended: normalize_trailing_sep(slice.to_vec()),
            });
        }

        let mut normalized = Vec::with_capacity(slice.len());
        for &c in slice {
            normalized.push(if c == SLASH { BACKSLASH } else { c });
        }
        let input_cstr = WideCString::from_utf16(&normalized)
            .map_err(|e| Error::io("normalize_path", String::from_utf16_lossy(slice), e.code()))?;

        let full = qx_win::fs::get_full_path_name(&input_cstr)
            .map_err(|e| Error::io("normalize_path", String::from_utf16_lossy(slice), e.code()))?;

        let extended = to_extended(&full);
        Ok(Self {
            extended: normalize_trailing_sep(extended),
        })
    }

    /// Normalizes an OS string (e.g. CLI argument or environment variable) into a `WidePath`.
    pub fn from_os_str(s: &OsStr) -> Result<Self, Error> {
        let wide: Vec<u16> = s.encode_wide().collect();
        Self::from_utf16(&wide)
    }

    /// Normalizes a Rust string slice into a `WidePath`.
    pub fn from_str_path(s: &str) -> Result<Self, Error> {
        let wide: Vec<u16> = s.encode_utf16().collect();
        Self::from_utf16(&wide)
    }

    /// Returns the default starting directory (`%USERPROFILE%`, falling back to `C:\`).
    pub fn default_start_dir() -> Self {
        if let Some(profile) = std::env::var_os("USERPROFILE")
            && let Ok(p) = Self::from_os_str(&profile)
        {
            return p;
        }
        Self {
            extended: "\\\\?\\C:\\".encode_utf16().collect(),
        }
    }

    /// Returns the extended Win32 path as a validated NUL-terminated `WideCString`.
    pub fn extended_cstr(&self) -> Result<WideCString, Error> {
        WideCString::from_utf16(&self.extended)
            .map_err(|e| Error::io("encode_path", self.to_lossy_utf8(), e.code()))
    }

    /// Returns the internal extended UTF-16 slice (`\\?\C:\...` or `\\?\UNC\...`).
    pub fn extended_utf16(&self) -> &[u16] {
        &self.extended
    }

    /// Returns the plain shell-compatible drive path (`C:\...`) iff stripping `\\?\` preserves
    /// exact semantics (no trailing dot/space, no DOS device names, not UNC or Volume GUID).
    pub fn plain_shell_cstr(&self) -> Option<WideCString> {
        let plain = plain_drive_path(&self.extended)?;
        WideCString::from_utf16(plain).ok()
    }

    /// Returns the `X:\` drive root for a drive-letter path, or `None` for UNC / Volume GUID.
    pub fn drive_root_cstr(&self) -> Option<WideCString> {
        if !is_drive_letter_extended(&self.extended) {
            return None;
        }
        let drive = self.extended[EXT_PREFIX.len()];
        WideCString::from_utf16(&[drive, COLON, BACKSLASH]).ok()
    }

    /// Returns `true` if stripping the `\\?\` verbatim prefix would lose semantics or change the
    /// resolved path when passed back through Win32 path normalization (`GetFullPathNameW`):
    /// - Any extended form other than drive-letter (`\\?\C:\...`) or UNC (`\\?\UNC\...`), such as
    ///   volume GUID paths (`\\?\Volume{GUID}\...`).
    /// - Any path component with a trailing space or dot, an empty/`.`/`..` component, or a
    ///   reserved DOS device name (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `COM¹`–`COM³`,
    ///   `LPT1`–`LPT9`, `LPT¹`–`LPT³`).
    pub fn needs_verbatim_prefix(&self) -> bool {
        extended_needs_verbatim(&self.extended)
    }

    /// Returns the user-facing UTF-16 display form (`C:\...` or `\\server\share\...`),
    /// preserving the `\\?\` verbatim prefix whenever the path cannot safely round-trip in normal
    /// form (such as volume GUID paths, folders with trailing spaces/dots, or DOS device names).
    pub fn display_utf16(&self) -> Vec<u16> {
        if self.needs_verbatim_prefix() {
            return self.extended.clone();
        }
        if let Some(rest) = self.extended.strip_prefix(&EXT_UNC_PREFIX) {
            let mut out = Vec::with_capacity(rest.len() + 2);
            out.push(BACKSLASH);
            out.push(BACKSLASH);
            out.extend_from_slice(rest);
            out
        } else if is_drive_letter_extended(&self.extended)
            && let Some(rest) = self.extended.strip_prefix(&EXT_PREFIX)
        {
            rest.to_vec()
        } else {
            self.extended.clone()
        }
    }

    /// Returns a concise UTF-16 tab label (leaf folder name, or root like `C:\` / `\\server\share`).
    pub fn leaf_name_utf16(&self) -> Vec<u16> {
        let root_len = root_prefix_len(&self.extended);
        let body = &self.extended[root_len..];
        let trimmed = body.strip_suffix(&[BACKSLASH]).unwrap_or(body);
        if !trimmed.is_empty() {
            let start = trimmed
                .iter()
                .rposition(|&c| c == BACKSLASH)
                .map_or(0, |p| p + 1);
            return trimmed[start..].to_vec();
        }
        let disp = self.display_utf16();
        // For UNC share root `\\server\share\`, trim trailing slash for compact tab title.
        if self.is_unc() && disp.ends_with(&[BACKSLASH]) {
            disp[..disp.len() - 1].to_vec()
        } else {
            disp
        }
    }

    /// Returns the user-facing server label for slow-network banners (`\\server` or `Z:`),
    /// or `None` for local paths.
    pub fn network_server_display_utf16(&self) -> Option<Vec<u16>> {
        if let Some(rest) = self.extended.strip_prefix(&EXT_UNC_PREFIX) {
            let end = rest
                .iter()
                .position(|&c| c == BACKSLASH)
                .unwrap_or(rest.len());
            if end == 0 {
                return None;
            }
            let mut out = Vec::with_capacity(2 + end);
            out.push(BACKSLASH);
            out.push(BACKSLASH);
            out.extend_from_slice(&rest[..end]);
            return Some(out);
        }
        if self.network_server_key().is_some()
            && self.extended.starts_with(&EXT_PREFIX)
            && self.extended.len() >= EXT_PREFIX.len() + 2
        {
            return Some(vec![self.extended[EXT_PREFIX.len()], COLON]);
        }
        None
    }

    /// Lossy UTF-8 string strictly for logging and error messages (never passed back to OS APIs).
    pub fn to_lossy_utf8(&self) -> String {
        String::from_utf16_lossy(&self.display_utf16())
    }

    /// Joins a single child name (UTF-16) onto this directory path.
    pub fn join_child(&self, child_name: &[u16]) -> Self {
        let mut out = Vec::with_capacity(self.extended.len() + 1 + child_name.len());
        out.extend_from_slice(&self.extended);
        if !out.ends_with(&[BACKSLASH]) {
            out.push(BACKSLASH);
        }
        out.extend_from_slice(child_name);
        Self {
            extended: normalize_trailing_sep(out),
        }
    }

    /// Returns the parent directory if not already at a drive or share root.
    pub fn parent(&self) -> Option<Self> {
        let root_len = root_prefix_len(&self.extended);
        if self.extended.len() <= root_len {
            return None;
        }
        let body = &self.extended[root_len..];
        let trimmed = body.strip_suffix(&[BACKSLASH]).unwrap_or(body);
        if trimmed.is_empty() {
            return None;
        }
        let parent_ext = match trimmed.iter().rposition(|&c| c == BACKSLASH) {
            Some(pos) => self.extended[..root_len + pos].to_vec(),
            None => self.extended[..root_len].to_vec(),
        };
        Some(Self {
            extended: normalize_trailing_sep(parent_ext),
        })
    }

    /// True if this path points to a UNC network share (`\\?\UNC\...`).
    pub fn is_unc(&self) -> bool {
        self.extended.starts_with(&EXT_UNC_PREFIX)
    }

    /// True if this path is on a network location: either a UNC share (`\\server\share`) or a
    /// mapped network drive letter (`GetDriveTypeW == DRIVE_REMOTE`, queried locally without
    /// network I/O).
    pub fn is_network(&self) -> bool {
        self.network_server_key().is_some()
    }

    /// Returns the normalized per-server admission key for network paths, or `None` for local paths.
    ///
    /// - For UNC paths (`\\?\UNC\server\share\...`): returns the server name (ASCII-lowercased),
    ///   so all shares/folders on the same server share one network worker slot.
    /// - For mapped network drives (`\\?\Z:\...` with `GetDriveTypeW == DRIVE_REMOTE`): returns
    ///   the normalized drive key (`"DRIVE:Z"`).
    pub fn network_server_key(&self) -> Option<Vec<u16>> {
        if let Some(rest) = self.extended.strip_prefix(&EXT_UNC_PREFIX) {
            let end = rest
                .iter()
                .position(|&c| c == BACKSLASH)
                .unwrap_or(rest.len());
            if end == 0 {
                return None;
            }
            let mut key = Vec::with_capacity(end);
            for &c in &rest[..end] {
                let lower = if (b'A' as u16..=b'Z' as u16).contains(&c) {
                    c + 32
                } else {
                    c
                };
                key.push(lower);
            }
            return Some(key);
        }
        // Check drive-letter root `\\?\X:\...` -> query `X:\` via `GetDriveTypeW`.
        if self.extended.starts_with(&EXT_PREFIX)
            && self.extended.len() >= EXT_PREFIX.len() + 2
            && self.extended[EXT_PREFIX.len() + 1] == COLON
        {
            let drive = self.extended[EXT_PREFIX.len()];
            let root = [drive, COLON, BACKSLASH];
            if let Ok(root_cstr) = WideCString::from_utf16(&root)
                && qx_win::fs::is_remote_drive_root(&root_cstr)
            {
                let upper = if (b'a' as u16..=b'z' as u16).contains(&drive) {
                    drive - 32
                } else {
                    drive
                };
                return Some(vec![
                    b'D' as u16,
                    b'R' as u16,
                    b'I' as u16,
                    b'V' as u16,
                    b'E' as u16,
                    COLON,
                    upper,
                ]);
            }
        }
        None
    }
}

/// Decides from a handle's final path (links resolved, see `qx_win::fs::final_path_of`) whether the
/// folder lives on a local volume: `\\?\UNC\...` is remote, `\\?\X:\...` is local unless `X:` is a
/// remote drive, and anything else (or a drive of unknown type or without a root) is unknown.
pub fn final_path_is_local(final_path: &[u16]) -> Option<bool> {
    if final_path.starts_with(&EXT_UNC_PREFIX) {
        return Some(false);
    }
    if !is_drive_letter_extended(final_path) {
        return None;
    }
    let root = WideCString::from_utf16(&[final_path[EXT_PREFIX.len()], COLON, BACKSLASH]).ok()?;
    qx_win::fs::drive_root_is_local(&root)
}

/// `\\?\X:\...` → `X:\...` (the form the shell takes), only when stripping the prefix keeps the
/// meaning (`needs_verbatim_prefix` on the whole path: no trailing dot or space, `.`/`..` or DOS
/// device component, so `reports.` can never turn into its sibling `reports`); `None` otherwise.
pub fn plain_drive_path(ext: &[u16]) -> Option<&[u16]> {
    (is_drive_letter_extended(ext) && !extended_needs_verbatim(ext))
        .then(|| &ext[EXT_PREFIX.len()..])
}

/// `WidePath::needs_verbatim_prefix` for any extended path.
fn extended_needs_verbatim(ext: &[u16]) -> bool {
    if !ext.starts_with(&EXT_UNC_PREFIX) && !is_drive_letter_extended(ext) {
        return true;
    }
    let body = &ext[root_prefix_len(ext)..];
    let trimmed = body.strip_suffix(&[BACKSLASH]).unwrap_or(body);
    if trimmed.is_empty() {
        return false;
    }
    trimmed.split(|&c| c == BACKSLASH).any(|comp| {
        comp.is_empty()
            || comp == [b'.' as u16]
            || comp == [b'.' as u16, b'.' as u16]
            || matches!(comp.last(), Some(&c) if c == b' ' as u16 || c == b'.' as u16)
            || is_dos_device_name(comp)
    })
}

/// Returns `true` if `ext` is an extended drive-letter path (`\\?\X:` or `\\?\X:\...`).
fn is_drive_letter_extended(ext: &[u16]) -> bool {
    if !ext.starts_with(&EXT_PREFIX) || ext.len() < EXT_PREFIX.len() + 2 {
        return false;
    }
    let drive = ext[EXT_PREFIX.len()];
    let is_ascii_alpha = (b'A' as u16..=b'Z' as u16).contains(&drive)
        || (b'a' as u16..=b'z' as u16).contains(&drive);
    is_ascii_alpha
        && ext[EXT_PREFIX.len() + 1] == COLON
        && (ext.len() == EXT_PREFIX.len() + 2 || ext[EXT_PREFIX.len() + 2] == BACKSLASH)
}

#[inline]
fn ascii_upper_u16(c: u16) -> u8 {
    if c <= 0x7F {
        (c as u8).to_ascii_uppercase()
    } else {
        0
    }
}

/// Returns `true` if `comp` is a Win32 reserved DOS device name (`CON`, `PRN`, `AUX`, `NUL`,
/// `COM1`–`COM9`, `COM¹`–`COM³`, `LPT1`–`LPT9`, `LPT¹`–`LPT³`), optionally followed by `.ext`.
fn is_dos_device_name(comp: &[u16]) -> bool {
    let raw_stem = comp.split(|&c| c == b'.' as u16).next().unwrap_or(comp);
    let end = raw_stem
        .iter()
        .rposition(|&c| c != b' ' as u16)
        .map_or(0, |p| p + 1);
    let stem = &raw_stem[..end];
    match stem.len() {
        3 => matches!(
            [
                ascii_upper_u16(stem[0]),
                ascii_upper_u16(stem[1]),
                ascii_upper_u16(stem[2]),
            ],
            [b'C', b'O', b'N'] | [b'P', b'R', b'N'] | [b'A', b'U', b'X'] | [b'N', b'U', b'L']
        ),
        4 => {
            let is_port = matches!(
                [
                    ascii_upper_u16(stem[0]),
                    ascii_upper_u16(stem[1]),
                    ascii_upper_u16(stem[2]),
                ],
                [b'C', b'O', b'M'] | [b'L', b'P', b'T']
            );
            let last = stem[3];
            let is_digit = (b'1' as u16..=b'9' as u16).contains(&last)
                || matches!(last, 0x00B9 | 0x00B2 | 0x00B3);
            is_port && is_digit
        }
        _ => false,
    }
}

fn to_extended(full: &[u16]) -> Vec<u16> {
    if full.starts_with(&EXT_PREFIX) {
        return full.to_vec();
    }
    // UNC path: `\\server\share...` -> `\\?\UNC\server\share...`
    if full.len() >= 2 && full[0] == BACKSLASH && full[1] == BACKSLASH {
        let mut out = Vec::with_capacity(EXT_UNC_PREFIX.len() + full.len() - 2);
        out.extend_from_slice(&EXT_UNC_PREFIX);
        out.extend_from_slice(&full[2..]);
        return out;
    }
    let mut out = Vec::with_capacity(EXT_PREFIX.len() + full.len());
    out.extend_from_slice(&EXT_PREFIX);
    out.extend_from_slice(full);
    out
}

/// Computes the length of the non-removable root prefix (`\\?\C:\`, `\\?\UNC\server\share\`, or
/// `\\?\Volume{GUID}\`).
fn root_prefix_len(ext: &[u16]) -> usize {
    if let Some(rest) = ext.strip_prefix(&EXT_UNC_PREFIX) {
        // Need `server\share` (or `server\share\`).
        let mut seps = 0usize;
        for (i, &c) in rest.iter().enumerate() {
            if c == BACKSLASH {
                seps += 1;
                if seps == 2 {
                    return EXT_UNC_PREFIX.len() + i + 1;
                }
            }
        }
        ext.len()
    } else if is_drive_letter_extended(ext) {
        if ext.get(EXT_PREFIX.len() + 2) == Some(&BACKSLASH) {
            EXT_PREFIX.len() + 3
        } else {
            EXT_PREFIX.len() + 2
        }
    } else if let Some(rest) = ext.strip_prefix(&EXT_PREFIX) {
        // Volume GUID or device root: `\\?\Volume{...}\...`
        match rest.iter().position(|&c| c == BACKSLASH) {
            Some(pos) => EXT_PREFIX.len() + pos + 1,
            None => ext.len(),
        }
    } else {
        ext.len()
    }
}

/// Strips redundant trailing backslashes except for drive roots (`\\?\C:\`) and UNC share roots.
fn normalize_trailing_sep(mut ext: Vec<u16>) -> Vec<u16> {
    // Ensure drive root `\\?\C:` has a trailing backslash `\\?\C:\`.
    if ext.starts_with(&EXT_PREFIX)
        && ext.len() == EXT_PREFIX.len() + 2
        && ext[EXT_PREFIX.len() + 1] == COLON
    {
        ext.push(BACKSLASH);
        return ext;
    }
    // Ensure UNC share root `\\?\UNC\server\share` has a trailing backslash so `CreateFileW`
    // opens the share root reliably across SMB redirectors.
    if let Some(rest) = ext.strip_prefix(&EXT_UNC_PREFIX) {
        let sep_count = rest.iter().filter(|&&c| c == BACKSLASH).count();
        if sep_count == 1 && !rest.ends_with(&[BACKSLASH]) {
            ext.push(BACKSLASH);
            return ext;
        }
    }
    let root_len = root_prefix_len(&ext);
    while ext.len() > root_len && ext.last() == Some(&BACKSLASH) {
        ext.pop();
    }
    ext
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_path_decides_local_volume() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert_eq!(
            final_path_is_local(&w(r"\\?\UNC\srv\share\dir")),
            Some(false)
        );
        assert_eq!(final_path_is_local(&w(r"\\?\C:\Windows")), Some(true));
        assert_eq!(final_path_is_local(&w(r"\\?\Volume{0}\dir")), None);
        assert_eq!(final_path_is_local(&w(r"C:\Windows")), None);
        // A drive letter with nothing mounted (DRIVE_NO_ROOT_DIR) is unknown, not local.
        // (Skipped when every letter is in use.)
        if let Some(free) = (b'A'..=b'Z')
            .rev()
            .map(char::from)
            .find(|d| !std::path::Path::new(&format!("{d}:\\")).exists())
        {
            assert_eq!(final_path_is_local(&w(&format!(r"\\?\{free}:\dir"))), None);
        }
    }

    /// The shell form drops `\\?\` only when that keeps the meaning of the whole path.
    #[test]
    fn plain_drive_path_keeps_verbatim_names_verbatim() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let plain = |s: &str| plain_drive_path(&w(s)).map(String::from_utf16_lossy);
        assert_eq!(plain(r"\\?\C:\a\b.exe").as_deref(), Some(r"C:\a\b.exe"));
        for verbatim in [
            r"\\?\C:\reports.\a.exe", // would become the sibling `reports`
            r"\\?\C:\space \a.exe",
            r"\\?\C:\d\a.exe.",
            r"\\?\C:\d\con",
            r"\\?\C:\d\..\a.exe",
            r"\\?\UNC\srv\share\a.exe",
            r"\\?\Volume{0}\a.exe",
        ] {
            assert_eq!(plain(verbatim), None, "{verbatim}");
        }
    }

    #[test]
    fn converts_local_and_unc_paths_to_extended_and_display() {
        let local = WidePath::from_str_path("C:\\Windows\\System32\\").unwrap();
        assert_eq!(local.to_lossy_utf8(), "C:\\Windows\\System32");
        assert!(!local.is_unc());
        assert_eq!(
            String::from_utf16_lossy(&local.extended),
            "\\\\?\\C:\\Windows\\System32"
        );

        let parent = local.parent().unwrap();
        assert_eq!(parent.to_lossy_utf8(), "C:\\Windows");
        let root = parent.parent().unwrap();
        assert_eq!(root.to_lossy_utf8(), "C:\\");
        assert!(root.parent().is_none());

        let joined = root.join_child(&"Temp".encode_utf16().collect::<Vec<_>>());
        assert_eq!(joined.to_lossy_utf8(), "C:\\Temp");
    }

    #[test]
    fn handles_unc_paths_and_parent() {
        let unc = WidePath::from_str_path("\\\\server\\share\\folder\\sub").unwrap();
        assert!(unc.is_unc());
        assert_eq!(unc.to_lossy_utf8(), "\\\\server\\share\\folder\\sub");
        assert_eq!(
            String::from_utf16_lossy(&unc.extended),
            "\\\\?\\UNC\\server\\share\\folder\\sub"
        );
        let p1 = unc.parent().unwrap();
        assert_eq!(p1.to_lossy_utf8(), "\\\\server\\share\\folder");
        let p2 = p1.parent().unwrap();
        assert_eq!(p2.to_lossy_utf8(), "\\\\server\\share\\");
        assert!(p2.parent().is_none());

        let share_root = WidePath::from_str_path("\\\\server\\share").unwrap();
        assert_eq!(
            String::from_utf16_lossy(&share_root.extended),
            "\\\\?\\UNC\\server\\share\\"
        );

        let same_a = WidePath::from_str_path("\\\\ServerA\\share1\\x").unwrap();
        let same_b = WidePath::from_str_path("\\\\servera\\share2\\y").unwrap();
        let other = WidePath::from_str_path("\\\\ServerB\\share1\\x").unwrap();
        assert_eq!(same_a.network_server_key(), same_b.network_server_key());
        assert_ne!(same_a.network_server_key(), other.network_server_key());
    }

    #[test]
    fn preserves_verbatim_extended_trailing_dot_and_surrogates() {
        // Contains a lone high surrogate 0xD800 and a trailing dot.
        let raw: Vec<u16> = "\\\\?\\C:\\dir\\"
            .encode_utf16()
            .chain([0xD800u16, b'.' as u16])
            .collect();
        let p = WidePath::from_utf16(&raw).unwrap();
        assert_eq!(p.extended, raw);
        // Must keep verbatim `\\?\` in display_utf16 so round-tripping through address bar preserves trailing dot.
        assert!(p.needs_verbatim_prefix());
        assert_eq!(p.display_utf16(), raw);

        // Trailing space folder keeps `\\?\` in display_utf16 and round-trips to itself, not sibling.
        let space_raw: Vec<u16> = "\\\\?\\C:\\tmp\\folder ".encode_utf16().collect();
        let space_path = WidePath::from_utf16(&space_raw).unwrap();
        assert!(space_path.needs_verbatim_prefix());
        let displayed = space_path.display_utf16();
        assert_eq!(displayed, space_raw);
        let round_tripped = WidePath::from_utf16(&displayed).unwrap();
        assert_eq!(round_tripped, space_path);

        // Volume GUID path must keep `\\?\` so it never resolves relative to CWD on resubmit.
        let vol_str = "\\\\?\\Volume{12345678-1234-1234-1234-123456789abc}\\docs";
        let vol_path = WidePath::from_str_path(vol_str).unwrap();
        assert!(vol_path.needs_verbatim_prefix());
        assert_eq!(vol_path.to_lossy_utf8(), vol_str);
        assert_eq!(
            WidePath::from_utf16(&vol_path.display_utf16()).unwrap(),
            vol_path
        );
        assert_eq!(
            vol_path.parent().unwrap().to_lossy_utf8(),
            "\\\\?\\Volume{12345678-1234-1234-1234-123456789abc}\\"
        );
        assert!(vol_path.parent().unwrap().parent().is_none());

        // Superscript reserved device names (COM¹-COM³, LPT¹-LPT³) must keep `\\?\`.
        for dev in [
            "COM\u{00B9}",
            "COM\u{00B2}",
            "COM\u{00B3}",
            "LPT\u{00B9}",
            "LPT\u{00B2}",
            "LPT\u{00B3}",
        ] {
            let s = format!("\\\\?\\C:\\tmp\\{dev}");
            let dp = WidePath::from_str_path(&s).unwrap();
            assert!(
                dp.needs_verbatim_prefix(),
                "expected verbatim prefix for {dev}"
            );
            assert_eq!(dp.to_lossy_utf8(), s);
            assert_eq!(WidePath::from_utf16(&dp.display_utf16()).unwrap(), dp);
        }
    }

    #[test]
    fn handles_long_paths_over_260_chars_and_leaf_server_labels() {
        let seg = "long_segment_name_0123456789_abcdef";
        let mut s = String::from("C:");
        for _ in 0..10 {
            s.push('\\');
            s.push_str(seg);
        }
        assert!(s.len() > 350);
        let lp = WidePath::from_str_path(&s).unwrap();
        assert_eq!(lp.to_lossy_utf8(), s);
        assert!(String::from_utf16_lossy(&lp.extended).starts_with("\\\\?\\C:\\"));
        assert_eq!(String::from_utf16_lossy(&lp.leaf_name_utf16()), seg);

        let root = WidePath::from_str_path("C:\\").unwrap();
        assert_eq!(String::from_utf16_lossy(&root.leaf_name_utf16()), "C:\\");
        assert!(root.network_server_display_utf16().is_none());

        let unc = WidePath::from_str_path("\\\\NasBox\\Media\\Movies").unwrap();
        assert_eq!(String::from_utf16_lossy(&unc.leaf_name_utf16()), "Movies");
        assert_eq!(
            String::from_utf16_lossy(&unc.network_server_display_utf16().unwrap()),
            "\\\\NasBox"
        );

        let unc_root = WidePath::from_str_path("\\\\NasBox\\Media").unwrap();
        assert_eq!(
            String::from_utf16_lossy(&unc_root.leaf_name_utf16()),
            "\\\\NasBox\\Media"
        );
    }
}

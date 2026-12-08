//! Safe Win32 Unicode normalization (`NormalizeString`) and ordinal case-insensitive comparison.
//!
//! Used by type-to-find and delta name matching so macOS NAS NFD (decomposed Hangul) names match
//! NFC keyboard input accurately (docs/architecture.md §2.5).

use windows::Win32::Globalization::{
    CSTR_EQUAL, CompareStringOrdinal, LCMAP_SORTKEY, LCMapStringEx, NORM_IGNORECASE,
    NormalizationC, NormalizeString, SORT_DIGITSASNUMBERS,
};

#[inline]
fn is_all_ascii(slice: &[u16]) -> bool {
    slice.iter().all(|&c| c < 0x80)
}

#[inline]
fn ascii_lower(c: u16) -> u16 {
    if (b'A' as u16..=b'Z' as u16).contains(&c) {
        c + 32
    } else {
        c
    }
}

/// Normalizes UTF-16 text to Unicode Normalization Form C (NFC) using Win32 `NormalizeString`.
///
/// Fast-paths pure ASCII with a direct copy (no OS call). Falls back to the original slice if
/// `NormalizeString` rejects invalid code units (e.g. unpaired NTFS surrogates).
pub fn normalize_nfc(input: &[u16]) -> Vec<u16> {
    if input.is_empty() || is_all_ascii(input) {
        return input.to_vec();
    }
    if i32::try_from(input.len()).is_err() {
        return input.to_vec();
    }
    // SAFETY: `input` is a valid UTF-16 slice; querying length with `None`.
    let est = unsafe { NormalizeString(NormalizationC, input, None) };
    if est <= 0 {
        return input.to_vec();
    }
    let mut cap = est as usize + 8;
    for _ in 0..3 {
        let mut buf = vec![0u16; cap];
        // SAFETY: `input` and `buf` are valid slices.
        let written = unsafe { NormalizeString(NormalizationC, input, Some(&mut buf)) };
        if written > 0 {
            buf.truncate((written as usize).min(buf.len()));
            return buf;
        }
        // Negative return on `ERROR_INSUFFICIENT_BUFFER` is `-estimated_len`.
        let needed = written.unsigned_abs() as usize;
        if needed <= cap {
            break;
        }
        cap = needed + 8;
    }
    input.to_vec()
}

/// Case-insensitive ordinal equality on UTF-16 slices (`CompareStringOrdinal(..., true)`).
pub fn equals_ignore_case(a: &[u16], b: &[u16]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if a.is_empty() {
        return true;
    }
    if is_all_ascii(a) && is_all_ascii(b) {
        return a
            .iter()
            .zip(b.iter())
            .all(|(&x, &y)| ascii_lower(x) == ascii_lower(y));
    }
    // SAFETY: Both slices are valid UTF-16 memory passed with explicit lengths.
    let res = unsafe { CompareStringOrdinal(a, b, true) };
    res == CSTR_EQUAL
}

/// Returns `true` if `haystack` starts with `needle_nfc` case-insensitively after NFC normalization.
///
/// `needle_nfc` should already be NFC-normalized via `normalize_nfc`. Pure-ASCII inputs run with
/// zero heap allocations.
pub fn starts_with_ignore_case_nfc(haystack: &[u16], needle_nfc: &[u16]) -> bool {
    if needle_nfc.is_empty() {
        return true;
    }
    if is_all_ascii(haystack) && is_all_ascii(needle_nfc) {
        if haystack.len() < needle_nfc.len() {
            return false;
        }
        return haystack[..needle_nfc.len()]
            .iter()
            .zip(needle_nfc.iter())
            .all(|(&h, &n)| ascii_lower(h) == ascii_lower(n));
    }
    let hay_nfc = normalize_nfc(haystack);
    if hay_nfc.len() < needle_nfc.len() {
        return false;
    }
    equals_ignore_case(&hay_nfc[..needle_nfc.len()], needle_nfc)
}

/// Appends the natural, locale-aware sort key of `name` to `out` and returns its length in bytes.
///
/// `LCMapStringEx(LCMAP_SORTKEY | NORM_IGNORECASE | SORT_DIGITSASNUMBERS)` with the user locale:
/// comparing two keys with `memcmp` gives Explorer-like order (`file2` < `file10`, Korean by the
/// user locale's collation). Returns 0 (empty key) for an empty name or if the call fails.
pub fn append_sort_key(name: &[u16], out: &mut Vec<u8>) -> usize {
    if name.is_empty() || i32::try_from(name.len()).is_err() {
        return 0;
    }
    let flags = LCMAP_SORTKEY | NORM_IGNORECASE.0 | SORT_DIGITSASNUMBERS.0;
    // With `LCMAP_SORTKEY` the destination length is in BYTES; the `windows` wrapper passes the
    // slice length (u16 count), so the API may write at most half of this buffer.
    let mut stack = [0u16; 1024];
    // SAFETY: `name` and `stack` are valid slices; the API writes at most `stack.len()` bytes.
    let n = unsafe {
        LCMapStringEx(
            windows::core::PCWSTR::null(),
            flags,
            name,
            Some(&mut stack),
            None,
            None,
            windows::Win32::Foundation::LPARAM(0),
        )
    };
    if n > 0 {
        // SAFETY: the API wrote `n` (<= stack.len()) bytes into `stack`'s storage.
        let bytes = unsafe { std::slice::from_raw_parts(stack.as_ptr().cast::<u8>(), n as usize) };
        out.extend_from_slice(bytes);
        return n as usize;
    }
    // Rare: key longer than the stack buffer. Query the size, then map into a heap buffer.
    // SAFETY: a `None` destination asks only for the required size in bytes.
    let need = unsafe {
        LCMapStringEx(
            windows::core::PCWSTR::null(),
            flags,
            name,
            None,
            None,
            None,
            windows::Win32::Foundation::LPARAM(0),
        )
    };
    if need <= 0 {
        return 0;
    }
    let mut heap = vec![0u16; need as usize];
    // SAFETY: `heap` holds `need` u16 (2x the `need` bytes the API may write).
    let n = unsafe {
        LCMapStringEx(
            windows::core::PCWSTR::null(),
            flags,
            name,
            Some(&mut heap),
            None,
            None,
            windows::Win32::Foundation::LPARAM(0),
        )
    };
    if n <= 0 {
        return 0;
    }
    // SAFETY: the API wrote `n` bytes into `heap`'s storage.
    let bytes = unsafe { std::slice::from_raw_parts(heap.as_ptr().cast::<u8>(), n as usize) };
    out.extend_from_slice(bytes);
    n as usize
}

/// Compares two names with the shell's `StrCmpLogicalW` (Explorer's ordering), used only to
/// check that precomputed sort keys give the same order.
pub fn compare_logical(a: &crate::WideCStr, b: &crate::WideCStr) -> std::cmp::Ordering {
    // SAFETY: both strings are valid NUL-terminated UTF-16.
    let r = unsafe {
        windows::Win32::UI::Shell::StrCmpLogicalW(
            windows::core::PCWSTR(a.as_slice_with_nul().as_ptr()),
            windows::core::PCWSTR(b.as_slice_with_nul().as_ptr()),
        )
    };
    r.cmp(&0)
}

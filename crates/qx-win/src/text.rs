//! Safe Win32 Unicode normalization (`NormalizeString`) and ordinal case-insensitive comparison.
//!
//! Used by type-to-find and delta name matching so macOS NAS NFD (decomposed Hangul) names match
//! NFC keyboard input accurately (docs/architecture.md §2.5).

use windows::Win32::Globalization::{
    CSTR_EQUAL, CompareStringOrdinal, NormalizationC, NormalizeString,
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

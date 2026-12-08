//! Validated NUL-terminated UTF-16 strings (`WideCStr`, `WideCString`) for Win32 boundaries.
//!
//! Guarantees NUL termination and absence of interior NULs in every build (debug and release),
//! preventing out-of-bounds reads when passing `PCWSTR` to Win32 APIs.

use std::ops::Deref;

use windows::Win32::Foundation::ERROR_INVALID_PARAMETER;
use windows::core::PCWSTR;

use crate::WinError;

/// Borrowed, validated NUL-terminated UTF-16 string with no interior NULs.
#[derive(Debug, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct WideCStr([u16]);

impl WideCStr {
    /// Validates `slice` in every build (debug and release): it must be non-empty, end with `0`,
    /// and contain no interior `0` code units.
    pub fn from_slice_with_nul(slice: &[u16]) -> Result<&Self, WinError> {
        let Some((&last, body)) = slice.split_last() else {
            return Err(WinError(ERROR_INVALID_PARAMETER.0));
        };
        if last != 0 || body.contains(&0) {
            return Err(WinError(ERROR_INVALID_PARAMETER.0));
        }
        // SAFETY: `WideCStr` is `#[repr(transparent)]` over `[u16]` and `slice` was just validated.
        Ok(unsafe { &*(slice as *const [u16] as *const Self) })
    }

    /// Returns the empty NUL-terminated UTF-16 string `""`.
    pub fn empty() -> &'static Self {
        static EMPTY: [u16; 1] = [0];
        // SAFETY: `EMPTY` is `[0]`, which is valid NUL-terminated UTF-16 with no interior NULs.
        unsafe { &*(&EMPTY as *const [u16] as *const Self) }
    }

    /// Returns the underlying slice including the trailing NUL terminator.
    pub fn as_slice_with_nul(&self) -> &[u16] {
        &self.0
    }

    /// Returns the underlying slice excluding the trailing NUL terminator.
    pub fn as_slice_without_nul(&self) -> &[u16] {
        &self.0[..self.0.len() - 1]
    }

    /// Returns a Win32 `PCWSTR` pointer valid for the lifetime of `&self`.
    pub(crate) fn as_pcwstr(&self) -> PCWSTR {
        PCWSTR(self.0.as_ptr())
    }
}

/// Owned, validated NUL-terminated UTF-16 string with no interior NULs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WideCString {
    buf: Vec<u16>,
}

impl WideCString {
    /// Encodes a Rust `&str` into a NUL-terminated UTF-16 string, rejecting interior NULs.
    pub fn new(s: &str) -> Result<Self, WinError> {
        let wide: Vec<u16> = s.encode_utf16().collect();
        Self::from_utf16(&wide)
    }

    /// Wraps a UTF-16 slice (without trailing NUL), rejecting any embedded NUL code unit.
    pub fn from_utf16(slice: &[u16]) -> Result<Self, WinError> {
        if slice.contains(&0) {
            return Err(WinError(ERROR_INVALID_PARAMETER.0));
        }
        let mut buf = Vec::with_capacity(slice.len() + 1);
        buf.extend_from_slice(slice);
        buf.push(0);
        Ok(Self { buf })
    }

    pub fn as_wide_cstr(&self) -> &WideCStr {
        // SAFETY: `self.buf` always ends with `0` and has no interior NULs by construction.
        unsafe { &*(self.buf.as_slice() as *const [u16] as *const WideCStr) }
    }
}

impl Deref for WideCString {
    type Target = WideCStr;

    fn deref(&self) -> &Self::Target {
        self.as_wide_cstr()
    }
}

impl AsRef<WideCStr> for WideCString {
    fn as_ref(&self) -> &WideCStr {
        self.as_wide_cstr()
    }
}

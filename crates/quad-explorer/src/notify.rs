//! Custom pane `WM_NOTIFY` definitions and strict validation per docs/architecture.md §1.3.
//!
//! Rules enforced on every `WM_NOTIFY`:
//! 1. Check `lParam != 0` and read ONLY `NMHDR` first.
//! 2. Verify `hdr.hwndFrom` matches one of our own child pane HWNDs (control ID alone is not enough).
//! 3. Verify `hdr.code` is a known notification before casting to the specific payload struct.
//! 4. Validate all indices, pointers, and capacities before use (always leaving room for NUL).

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::Controls::NMHDR;

/// Custom notification codes in the application-defined range (`NM_FIRST` minus offset).
pub const QXN_PANE_ACTIVATED: u32 = 0xFFFF_FE01;
pub const QXN_ROW_ACTIVATED: u32 = 0xFFFF_FE02;
pub const QXN_GO_UP: u32 = 0xFFFF_FE03;
pub const QXN_QUERY_TEXT: u32 = 0xFFFF_FE04;

#[repr(C)]
pub struct NmPaneActivated {
    pub hdr: NMHDR,
}

#[repr(C)]
pub struct NmRowActivated {
    pub hdr: NMHDR,
    pub row: usize,
}

#[repr(C)]
pub struct NmGoUp {
    pub hdr: NMHDR,
}

/// Optional text-query notification demonstrating pointer + capacity + index validation (§1.3).
#[repr(C)]
pub struct NmQueryText {
    pub hdr: NMHDR,
    pub row: i32,
    pub col: i32,
    pub buf: *mut u16,
    pub buf_cap: i32,
}

/// Validated notification action decoded from a `WM_NOTIFY` message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneNotifyAction {
    PaneActivated { pane_index: usize },
    RowActivated { pane_index: usize, row: usize },
    GoUp { pane_index: usize },
}

/// Decodes and validates a `WM_NOTIFY` `lParam` following every rule in docs/architecture.md §1.3.
///
/// # Safety
/// `lparam` must be 0 or the `LPARAM` delivered by Win32 `WM_NOTIFY` pointing to an `NMHDR`-headed
/// structure matching its `code`.
pub unsafe fn decode_pane_notify(
    lparam: LPARAM,
    pane_hwnds: &[HWND],
    row_counts: &[usize],
) -> Option<PaneNotifyAction> {
    // 1. Check `lParam` is non-null and read ONLY `NMHDR` first.
    let hdr = unsafe { qx_win::user::decode_nmhdr(lparam) }?;

    // 2. Match `hwndFrom` strictly against our own child pane HWNDs (not control ID).
    let pane_index = pane_hwnds.iter().position(|&h| h == hdr.hwndFrom)?;

    // 3. Check `code` is a known notification BEFORE casting to a larger struct.
    match hdr.code {
        QXN_PANE_ACTIVATED => Some(PaneNotifyAction::PaneActivated { pane_index }),
        QXN_ROW_ACTIVATED => {
            // SAFETY: `hdr.hwndFrom` is our own pane and `hdr.code == QXN_ROW_ACTIVATED`.
            let payload = unsafe { &*(lparam.0 as *const NmRowActivated) };
            // 4. Validate row index is within the current model; out-of-range is ignored safely.
            let max_rows = row_counts.get(pane_index).copied().unwrap_or(0);
            if payload.row < max_rows {
                Some(PaneNotifyAction::RowActivated {
                    pane_index,
                    row: payload.row,
                })
            } else {
                None
            }
        }
        QXN_GO_UP => Some(PaneNotifyAction::GoUp { pane_index }),
        _ => None,
    }
}

/// Handles a `QXN_QUERY_TEXT` notification with strict pointer, capacity, and bounds validation.
///
/// Copies UTF-16 text into `buf` (always leaving space for a trailing NUL). Returns the number of
/// code units written (excluding NUL), or `None` if validation rejected the message.
///
/// # Safety
/// `lparam` must be 0 or a valid `WM_NOTIFY` pointer to an `NMHDR`. When `hdr.hwndFrom` matches
/// one of our own child panes, `hdr.code == QXN_QUERY_TEXT`, `req.buf` is non-null, and
/// `req.buf_cap > 0`, the internal sender guarantees `req.buf` is a properly aligned, writable
/// buffer of at least `req.buf_cap` `u16` code units valid for the duration of this call.
pub unsafe fn handle_query_text<F>(
    lparam: LPARAM,
    pane_hwnds: &[HWND],
    row_counts: &[usize],
    col_count: usize,
    mut fetch_utf16: F,
) -> Option<usize>
where
    F: FnMut(usize, usize, usize) -> Option<Vec<u16>>,
{
    let hdr = unsafe { qx_win::user::decode_nmhdr(lparam) }?;
    let pane_index = pane_hwnds.iter().position(|&h| h == hdr.hwndFrom)?;
    if hdr.code != QXN_QUERY_TEXT {
        return None;
    }

    // SAFETY: `hwndFrom` matched our child pane and `code == QXN_QUERY_TEXT`.
    let req = unsafe { &mut *(lparam.0 as *mut NmQueryText) };

    // Validate output pointer and capacity (> 0, room for NUL terminator).
    if req.buf.is_null() || req.buf_cap <= 0 {
        return None;
    }
    let row = usize::try_from(req.row).ok()?;
    let col = usize::try_from(req.col).ok()?;
    let max_rows = row_counts.get(pane_index).copied().unwrap_or(0);
    if row >= max_rows || col >= col_count {
        return None;
    }

    let text = fetch_utf16(pane_index, row, col)?;
    let cap = req.buf_cap as usize;
    // SAFETY: Caller passed a valid output buffer of `cap` `u16`s, checked non-null and > 0.
    let dst = unsafe { std::slice::from_raw_parts_mut(req.buf, cap) };
    let copy_len = text.len().min(cap - 1);
    dst[..copy_len].copy_from_slice(&text[..copy_len]);
    dst[copy_len] = 0;
    Some(copy_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ffi::c_void;

    fn fake_hwnd(n: usize) -> HWND {
        HWND(n as *mut c_void)
    }

    #[test]
    fn rejects_null_lparam_unknown_sender_unknown_code_and_oob_row() {
        let panes = [fake_hwnd(0x100), fake_hwnd(0x200)];
        let counts = [5usize, 10usize];

        // Null lParam.
        assert_eq!(
            unsafe { decode_pane_notify(LPARAM(0), &panes, &counts) },
            None
        );

        // Unknown hwndFrom even with a matching idFrom and valid code.
        let spoofed = NmPaneActivated {
            hdr: NMHDR {
                hwndFrom: fake_hwnd(0x999),
                idFrom: 0,
                code: QXN_PANE_ACTIVATED,
            },
        };
        assert_eq!(
            unsafe { decode_pane_notify(LPARAM(&spoofed as *const _ as isize), &panes, &counts,) },
            None
        );

        // Unknown code from a valid child pane.
        let unknown_code = NmPaneActivated {
            hdr: NMHDR {
                hwndFrom: panes[0],
                idFrom: 0,
                code: 0xDEAD_BEEF,
            },
        };
        assert_eq!(
            unsafe {
                decode_pane_notify(LPARAM(&unknown_code as *const _ as isize), &panes, &counts)
            },
            None
        );

        // Out-of-range row index is safely ignored.
        let oob_row = NmRowActivated {
            hdr: NMHDR {
                hwndFrom: panes[0],
                idFrom: 0,
                code: QXN_ROW_ACTIVATED,
            },
            row: 5, // counts[0] == 5
        };
        assert_eq!(
            unsafe { decode_pane_notify(LPARAM(&oob_row as *const _ as isize), &panes, &counts,) },
            None
        );

        // Valid row activation decodes cleanly.
        let ok_row = NmRowActivated {
            hdr: NMHDR {
                hwndFrom: panes[1],
                idFrom: 1,
                code: QXN_ROW_ACTIVATED,
            },
            row: 9,
        };
        assert_eq!(
            unsafe { decode_pane_notify(LPARAM(&ok_row as *const _ as isize), &panes, &counts) },
            Some(PaneNotifyAction::RowActivated {
                pane_index: 1,
                row: 9
            })
        );
    }

    #[test]
    fn query_text_validates_pointer_capacity_bounds_and_nul_terminates() {
        let panes = [fake_hwnd(0x100)];
        let counts = [3usize];

        // Null pointer rejected.
        let mut null_req = NmQueryText {
            hdr: NMHDR {
                hwndFrom: panes[0],
                idFrom: 0,
                code: QXN_QUERY_TEXT,
            },
            row: 0,
            col: 0,
            buf: std::ptr::null_mut(),
            buf_cap: 16,
        };
        assert_eq!(
            unsafe {
                handle_query_text(
                    LPARAM(&mut null_req as *mut _ as isize),
                    &panes,
                    &counts,
                    3,
                    |_, _, _| Some("hello".encode_utf16().collect()),
                )
            },
            None
        );

        // Zero capacity rejected.
        let mut buf = [0xFFFFu16; 4];
        let mut zero_cap = NmQueryText {
            hdr: NMHDR {
                hwndFrom: panes[0],
                idFrom: 0,
                code: QXN_QUERY_TEXT,
            },
            row: 0,
            col: 0,
            buf: buf.as_mut_ptr(),
            buf_cap: 0,
        };
        assert_eq!(
            unsafe {
                handle_query_text(
                    LPARAM(&mut zero_cap as *mut _ as isize),
                    &panes,
                    &counts,
                    3,
                    |_, _, _| Some("hello".encode_utf16().collect()),
                )
            },
            None
        );

        // Negative row or OOB column rejected.
        let mut neg_row = NmQueryText {
            hdr: NMHDR {
                hwndFrom: panes[0],
                idFrom: 0,
                code: QXN_QUERY_TEXT,
            },
            row: -1,
            col: 0,
            buf: buf.as_mut_ptr(),
            buf_cap: 4,
        };
        assert_eq!(
            unsafe {
                handle_query_text(
                    LPARAM(&mut neg_row as *mut _ as isize),
                    &panes,
                    &counts,
                    3,
                    |_, _, _| Some("hello".encode_utf16().collect()),
                )
            },
            None
        );

        // Valid request truncates safely and writes trailing NUL.
        let mut ok_req = NmQueryText {
            hdr: NMHDR {
                hwndFrom: panes[0],
                idFrom: 0,
                code: QXN_QUERY_TEXT,
            },
            row: 1,
            col: 0,
            buf: buf.as_mut_ptr(),
            buf_cap: 4,
        };
        let written = unsafe {
            handle_query_text(
                LPARAM(&mut ok_req as *mut _ as isize),
                &panes,
                &counts,
                3,
                |_, _, _| Some("hello".encode_utf16().collect()),
            )
        };
        assert_eq!(written, Some(3));
        assert_eq!(buf, [b'h' as u16, b'e' as u16, b'l' as u16, 0]);
    }
}

//! Native Win32 dialogs (conflict, read-only, non-recyclable, new folder) and bottom progress
//! strip for file operations (docs/architecture.md §3).
//!
//! Every modal dialog uses `OwnedWindow` + RAII GDI `Font`/`Brush` + `OwnerDisableGuard` and runs
//! strictly OUTSIDE any `APP` `RefCell` borrow. Nothing is allocated per paint in the progress
//! strip, and its height is 0 when idle (zero timers, 0% idle CPU).

use std::cell::Cell;

use qx_core::file_ops::{
    ConflictChoice, ConflictDecision, CreatedDestRecord, FileOpReport, NonRecyclableDecision,
    OpKind, PartialMoveReason, ReadOnlyDecision, SkipReason,
};
use qx_win::gdi::rgb;
use qx_win::text::equals_ignore_case;
use qx_win::user::{
    WindowSpec, adjust_window_rect_for_dpi, enable_window, get_window_rect, get_window_text_utf16,
    get_window_user_data, is_checkbox_checked, register_window_class, run_modal_dialog_loop,
    scale_for_dpi, set_control_font, set_edit_selection, set_focus, set_foreground_window,
    set_window_user_data,
};
use qx_win::{Brush, Font, OwnedWindow, PaintDc, SharedCursor, WideCStr, WideCString, WinError};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{HDC, SetBkMode, SetTextColor, TRANSPARENT};
use windows::Win32::UI::WindowsAndMessaging::{
    BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, DS_MODALFRAME, DefWindowProcW,
    ES_AUTOHSCROLL, IDCANCEL, IDOK, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND,
    WM_CTLCOLORBTN, WM_CTLCOLORSTATIC, WM_ERASEBKGND, WM_PAINT, WS_BORDER, WS_CAPTION, WS_CHILD,
    WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

use crate::theme::Theme;

const MODAL_DIALOG_CLASS: &str = "QxFileOpDialog";

// =================================================================================================
// Bottom progress strip & summary banner (painted inside `main_hwnd`'s `WM_PAINT`)
// =================================================================================================

/// Bottom strip state owned by `App`. Height is `0` when `Hidden`.
pub enum FileOpBanner {
    Hidden,
    Active {
        kind: OpKind,
        current_item: Vec<u16>,
        items_done: u64,
        items_total: u64,
        bytes_done: u64,
        bytes_total: u64,
        queued_ops: usize,
        cancelling: bool,
    },
    Summary {
        text: Vec<u16>,
        is_warning: bool,
        unmoved_created_copies: Vec<CreatedDestRecord>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BannerHit {
    None,
    Cancel,
    RemoveCopies,
    Dismiss,
}

impl FileOpBanner {
    pub fn is_visible(&self) -> bool {
        !matches!(self, Self::Hidden)
    }

    pub fn height(&self, theme: &Theme) -> i32 {
        if self.is_visible() {
            scale_for_dpi(32, theme.dpi).max(26)
        } else {
            0
        }
    }
}

struct BannerLayout {
    strip: RECT,
    primary_btn: Option<RECT>,
    secondary_btn: Option<RECT>,
    text_rect: RECT,
    progress_rect: Option<RECT>,
}

fn compute_banner_layout(
    banner: &FileOpBanner,
    client_w: i32,
    client_h: i32,
    theme: &Theme,
) -> Option<BannerLayout> {
    let h = banner.height(theme);
    if h <= 0 || client_w <= 0 || client_h < h {
        return None;
    }
    let strip = RECT {
        left: 0,
        top: client_h - h,
        right: client_w,
        bottom: client_h,
    };
    let pad = theme.pad_x;
    let btn_h = (h - scale_for_dpi(8, theme.dpi)).max(18);
    let btn_top = strip.top + (h - btn_h) / 2;
    let btn_bottom = btn_top + btn_h;

    match banner {
        FileOpBanner::Hidden => None,
        FileOpBanner::Active { .. } => {
            let cancel_w = scale_for_dpi(76, theme.dpi);
            let cancel_rc = RECT {
                left: (client_w - pad - cancel_w).max(pad),
                top: btn_top,
                right: (client_w - pad).max(pad),
                bottom: btn_bottom,
            };
            let bar_w = scale_for_dpi(120, theme.dpi).min((client_w / 4).max(40));
            let bar_h = scale_for_dpi(10, theme.dpi).max(6);
            let bar_top = strip.top + (h - bar_h) / 2;
            let bar_rc = RECT {
                left: pad,
                top: bar_top,
                right: (pad + bar_w).min(cancel_rc.left - pad).max(pad),
                bottom: bar_top + bar_h,
            };
            let text_left = if bar_rc.right > bar_rc.left + 16 {
                bar_rc.right + pad
            } else {
                pad
            };
            Some(BannerLayout {
                strip,
                primary_btn: Some(cancel_rc),
                secondary_btn: None,
                text_rect: RECT {
                    left: text_left,
                    top: strip.top,
                    right: (cancel_rc.left - pad).max(text_left),
                    bottom: strip.bottom,
                },
                progress_rect: (bar_rc.right > bar_rc.left + 16).then_some(bar_rc),
            })
        }
        FileOpBanner::Summary {
            unmoved_created_copies,
            ..
        } => {
            let dismiss_w = scale_for_dpi(72, theme.dpi);
            let dismiss_rc = RECT {
                left: (client_w - pad - dismiss_w).max(pad),
                top: btn_top,
                right: (client_w - pad).max(pad),
                bottom: btn_bottom,
            };
            let remove_rc = if !unmoved_created_copies.is_empty() {
                let rem_w = scale_for_dpi(116, theme.dpi);
                let right = (dismiss_rc.left - pad).max(pad);
                Some(RECT {
                    left: (right - rem_w).max(pad),
                    top: btn_top,
                    right,
                    bottom: btn_bottom,
                })
            } else {
                None
            };
            let text_right = remove_rc.map_or(dismiss_rc.left, |r| r.left) - pad;
            Some(BannerLayout {
                strip,
                primary_btn: Some(dismiss_rc),
                secondary_btn: remove_rc,
                text_rect: RECT {
                    left: pad,
                    top: strip.top,
                    right: text_right.max(pad),
                    bottom: strip.bottom,
                },
                progress_rect: None,
            })
        }
    }
}

fn rect_contains(rc: RECT, x: i32, y: i32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

pub fn hit_test_banner(
    banner: &FileOpBanner,
    client_w: i32,
    client_h: i32,
    theme: &Theme,
    x: i32,
    y: i32,
) -> BannerHit {
    let Some(layout) = compute_banner_layout(banner, client_w, client_h, theme) else {
        return BannerHit::None;
    };
    if !rect_contains(layout.strip, x, y) {
        return BannerHit::None;
    }
    match banner {
        FileOpBanner::Hidden => BannerHit::None,
        FileOpBanner::Active { .. } => {
            if layout.primary_btn.is_some_and(|rc| rect_contains(rc, x, y)) {
                BannerHit::Cancel
            } else {
                BannerHit::None
            }
        }
        FileOpBanner::Summary { .. } => {
            if layout
                .secondary_btn
                .is_some_and(|rc| rect_contains(rc, x, y))
            {
                BannerHit::RemoveCopies
            } else if layout.primary_btn.is_some_and(|rc| rect_contains(rc, x, y)) {
                BannerHit::Dismiss
            } else {
                BannerHit::None
            }
        }
    }
}

fn draw_strip_button(dc: &PaintDc, rc: RECT, label: &str, theme: &Theme) {
    if rc.right <= rc.left + 8 {
        return;
    }
    dc.fill_rect(rc, &theme.btn_bg_brush);
    {
        let _pen = dc.select(&theme.active_border_pen);
        dc.draw_line(rc.left, rc.top, rc.right, rc.top);
        dc.draw_line(rc.left, rc.bottom - 1, rc.right, rc.bottom - 1);
        dc.draw_line(rc.left, rc.top, rc.left, rc.bottom);
        dc.draw_line(rc.right - 1, rc.top, rc.right - 1, rc.bottom);
    }
    let wide: Vec<u16> = label.encode_utf16().collect();
    let _font = dc.select(&theme.font);
    dc.set_bk_transparent();
    dc.set_text_color(theme.header_text_color);
    let tx = rc.left + scale_for_dpi(8, theme.dpi);
    let ty = rc.top + ((rc.bottom - rc.top - scale_for_dpi(14, theme.dpi)) / 2).max(1);
    dc.draw_text_utf16(tx, ty, rc, &wide);
}

fn format_bytes_short(b: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let f = b as f64;
    if f >= GIB {
        format!("{:.1} GB", f / GIB)
    } else if f >= MIB {
        format!("{:.1} MB", f / MIB)
    } else if f >= KIB {
        format!("{:.0} KB", f / KIB)
    } else {
        format!("{b} B")
    }
}

fn op_verb(kind: OpKind) -> &'static str {
    match kind {
        OpKind::Copy => "Copying",
        OpKind::Move => "Moving",
        OpKind::PermanentDelete => "Deleting permanently",
        OpKind::RecycleBinDelete => "Recycling",
        OpKind::Rename => "Renaming",
        OpKind::NewFolder => "Creating folder",
    }
}

pub fn paint_banner(
    dc: &PaintDc,
    banner: &FileOpBanner,
    client_w: i32,
    client_h: i32,
    theme: &Theme,
) {
    let Some(layout) = compute_banner_layout(banner, client_w, client_h, theme) else {
        return;
    };
    dc.fill_rect(layout.strip, &theme.header_bg_brush);
    {
        let _pen = dc.select(&theme.border_pen);
        dc.draw_line(
            layout.strip.left,
            layout.strip.top,
            layout.strip.right,
            layout.strip.top,
        );
    }

    let text_y = layout.strip.top
        + ((layout.strip.bottom - layout.strip.top - scale_for_dpi(14, theme.dpi)) / 2).max(2);

    match banner {
        FileOpBanner::Hidden => {}
        FileOpBanner::Active {
            kind,
            current_item,
            items_done,
            items_total,
            bytes_done,
            bytes_total,
            queued_ops,
            cancelling,
        } => {
            if let Some(bar_rc) = layout.progress_rect {
                dc.fill_rect(bar_rc, &theme.bg_brush);
                let frac = if *bytes_total > 0 {
                    (*bytes_done as f64 / *bytes_total as f64).clamp(0.0, 1.0)
                } else if *items_total > 0 {
                    (*items_done as f64 / *items_total as f64).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let fill_w = ((bar_rc.right - bar_rc.left) as f64 * frac) as i32;
                if fill_w > 0 {
                    dc.fill_rect(
                        RECT {
                            left: bar_rc.left,
                            top: bar_rc.top,
                            right: (bar_rc.left + fill_w).min(bar_rc.right),
                            bottom: bar_rc.bottom,
                        },
                        &theme.splitter_active_brush,
                    );
                }
                let _pen = dc.select(&theme.border_pen);
                dc.draw_line(bar_rc.left, bar_rc.top, bar_rc.right, bar_rc.top);
                dc.draw_line(
                    bar_rc.left,
                    bar_rc.bottom - 1,
                    bar_rc.right,
                    bar_rc.bottom - 1,
                );
                dc.draw_line(bar_rc.left, bar_rc.top, bar_rc.left, bar_rc.bottom);
                dc.draw_line(
                    bar_rc.right - 1,
                    bar_rc.top,
                    bar_rc.right - 1,
                    bar_rc.bottom,
                );
            }

            let mut status = if *cancelling {
                "Cancelling... ".to_string()
            } else {
                format!("{} ", op_verb(*kind))
            };
            if *items_total > 0 {
                status.push_str(&format!("{items_done}/{items_total}"));
            }
            if *bytes_total > 0 {
                status.push_str(&format!(
                    " ({} / {})",
                    format_bytes_short(*bytes_done),
                    format_bytes_short(*bytes_total)
                ));
            }
            if !current_item.is_empty() {
                status.push_str(" — ");
                status.push_str(&String::from_utf16_lossy(current_item));
            }
            if *queued_ops > 0 {
                status.push_str(&format!("  [+{queued_ops} queued]"));
            }

            let wide: Vec<u16> = status.encode_utf16().collect();
            let _font = dc.select(&theme.font);
            dc.set_bk_transparent();
            dc.set_text_color(theme.header_text_color);
            dc.draw_text_utf16(layout.text_rect.left, text_y, layout.text_rect, &wide);

            if let Some(cancel_rc) = layout.primary_btn {
                draw_strip_button(
                    dc,
                    cancel_rc,
                    if *cancelling { "Stopping" } else { "Cancel" },
                    theme,
                );
            }
        }
        FileOpBanner::Summary {
            text, is_warning, ..
        } => {
            let _font = dc.select(&theme.font);
            dc.set_bk_transparent();
            dc.set_text_color(if *is_warning {
                theme.error_text_color
            } else {
                theme.header_text_color
            });
            dc.draw_text_utf16(layout.text_rect.left, text_y, layout.text_rect, text);

            if let Some(rem_rc) = layout.secondary_btn {
                draw_strip_button(dc, rem_rc, "Remove copies", theme);
            }
            if let Some(dismiss_rc) = layout.primary_btn {
                draw_strip_button(dc, dismiss_rc, "Dismiss", theme);
            }
        }
    }
}

/// Converts a completed `FileOpReport` into a `FileOpBanner`.
///
/// Clean, zero-issue completions auto-hide; Recycle Bin accounting with any permanent delete,
/// skip, failure, or abort, as well as partial moves, cancellations, EFS skips, and errors stay
/// visible with clear reporting (and optional cleanup of unmoved created copies).
pub fn banner_from_report(report: FileOpReport) -> FileOpBanner {
    if let Some(ref acc) = report.recycle {
        let interesting = acc.deleted_permanently > 0
            || acc.skipped > 0
            || acc.failed > 0
            || acc.not_reached > 0
            || acc.aborted
            || !acc.replaced.is_empty()
            || !acc.uncertain.is_empty()
            || !acc.guards_left.is_empty()
            || !acc.guards_only_copy.is_empty()
            || !acc.unverified_names.is_empty()
            || report.cancelled;
        if !interesting {
            return FileOpBanner::Hidden;
        }
        return FileOpBanner::Summary {
            text: acc.format_summary().encode_utf16().collect(),
            is_warning: acc.failed > 0
                || acc.deleted_permanently > 0
                || !acc.replaced.is_empty()
                || !acc.uncertain.is_empty()
                || !acc.guards_left.is_empty()
                || !acc.guards_only_copy.is_empty()
                || !acc.unverified_names.is_empty(),
            unmoved_created_copies: Vec::new(),
        };
    }

    let has_issues = report.cancelled
        || !report.failed.is_empty()
        || !report.skipped.is_empty()
        || !report.partial_moves.is_empty();
    if !has_issues {
        return FileOpBanner::Hidden;
    }

    let uncertain = report
        .partial_moves
        .iter()
        .filter(|p| matches!(p.reason, PartialMoveReason::ClearDeleteMarkFailed(_)))
        .count();
    let mut parts: Vec<String> = Vec::new();
    if report.cancelled {
        parts.push(format!("Cancelled ({} completed)", report.succeeded));
    } else if !report.partial_moves.is_empty() {
        let kept = report.partial_moves.len() - uncertain;
        parts.push(format!(
            "Partial move: {} moved, {kept} kept at source (source kept, copy kept)",
            report.succeeded
        ));
    }
    let cleanup_uncertain: Vec<&str> = report
        .failed
        .iter()
        .filter(|f| f.op == qx_core::file_ops::CLEANUP_UNCERTAIN_OP)
        .map(|f| f.path.as_str())
        .collect();
    if !cleanup_uncertain.is_empty() {
        parts.push(format!(
            "{} copy(ies) changed after the check and were not removed, but the delete mark could not be cleared, so they may still disappear: {}",
            cleanup_uncertain.len(),
            cleanup_uncertain.join(", ")
        ));
    }
    if uncertain > 0 {
        parts.push(format!(
            "{uncertain} source(s) may already be gone: the copy is kept and is not offered for removal"
        ));
    } else if report.succeeded > 0 {
        parts.push(format!("Completed: {}", report.succeeded));
    }

    let efs_count = report
        .skipped
        .iter()
        .filter(|s| s.reason == SkipReason::EncryptedEfs)
        .count();
    if efs_count > 0 {
        parts.push(format!("Skipped EFS encrypted: {efs_count}"));
    }
    let other_skipped = report.skipped.len().saturating_sub(efs_count);
    if other_skipped > 0 {
        parts.push(format!("Skipped: {other_skipped}"));
    }
    let other_failed: Vec<_> = report
        .failed
        .iter()
        .filter(|f| f.op != qx_core::file_ops::CLEANUP_UNCERTAIN_OP)
        .collect();
    if let Some(first) = other_failed.first() {
        parts.push(format!(
            "Failed: {} (first: {}, error {})",
            other_failed.len(),
            first.path,
            first.code
        ));
    }

    let summary = parts.join(". ") + ".";
    FileOpBanner::Summary {
        text: summary.encode_utf16().collect(),
        is_warning: !report.failed.is_empty() || !report.partial_moves.is_empty() || efs_count > 0,
        unmoved_created_copies: report.unmoved_created_copies,
    }
}

// =================================================================================================
// Small naming helpers for New Folder & Inline Rename
// =================================================================================================

/// Picks `"New folder"`, `"New folder (2)"`, etc. avoiding case-insensitive collision with `existing`.
pub fn unique_new_folder_name(existing: &[Vec<u16>]) -> Vec<u16> {
    let base: Vec<u16> = "New folder".encode_utf16().collect();
    if !existing.iter().any(|e| equals_ignore_case(e, &base)) {
        return base;
    }
    for n in 2..1000u32 {
        let cand: Vec<u16> = format!("New folder ({n})").encode_utf16().collect();
        if !existing.iter().any(|e| equals_ignore_case(e, &cand)) {
            return cand;
        }
    }
    base
}

/// Returns the end code-unit offset for initial selection when inline-renaming `name` (stem only
/// for files with an extension, entire name for folders or leading-dot files).
pub fn rename_stem_selection_end(name: &[u16], is_dir: bool) -> isize {
    if is_dir {
        return -1;
    }
    if let Some(dot) = name.iter().rposition(|&c| c == b'.' as u16)
        && dot > 0
    {
        return dot as isize;
    }
    -1
}

// =================================================================================================
// Native Win32 modal dialog framework (zero raw DestroyWindow, zero static state)
// =================================================================================================

struct DialogState<'a> {
    done: Cell<bool>,
    clicked_id: Cell<usize>,
    default_id: usize,
    bg_brush: &'a Brush,
}

struct OwnerDisableGuard {
    owner: HWND,
}

impl OwnerDisableGuard {
    fn lock(owner: HWND) -> Self {
        if !owner.is_invalid() {
            enable_window(owner, false);
        }
        Self { owner }
    }
}

impl Drop for OwnerDisableGuard {
    fn drop(&mut self) {
        if !self.owner.is_invalid() {
            enable_window(self.owner, true);
            set_foreground_window(self.owner);
        }
    }
}

struct UserDataGuard(HWND);

impl Drop for UserDataGuard {
    fn drop(&mut self) {
        set_window_user_data(self.0, 0);
    }
}

extern "system" fn modal_dialog_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let ptr = get_window_user_data(hwnd) as *const DialogState<'_>;
    match msg {
        WM_CLOSE => {
            if !ptr.is_null() {
                // SAFETY: `ptr` points to stack-local `DialogState` alive while modal loop runs.
                let st = unsafe { &*ptr };
                st.clicked_id.set(IDCANCEL.0 as usize);
                st.done.set(true);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wp.0 & 0xFFFF;
            if !ptr.is_null() && cmd >= 1 {
                // SAFETY: `ptr` points to stack-local `DialogState` alive while modal loop runs.
                let st = unsafe { &*ptr };
                if cmd == IDOK.0 as usize {
                    st.clicked_id.set(st.default_id);
                    st.done.set(true);
                    return LRESULT(0);
                }
                if cmd == IDCANCEL.0 as usize || cmd >= 100 {
                    st.clicked_id.set(cmd);
                    st.done.set(true);
                    return LRESULT(0);
                }
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            if let Ok(dc) = PaintDc::begin(hwnd)
                && !ptr.is_null()
            {
                // SAFETY: `ptr` points to stack-local `DialogState` whose `bg_brush` outlives dialog.
                let st = unsafe { &*ptr };
                let rc = dc.paint_rect();
                dc.fill_rect(rc, st.bg_brush);
            }
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            if !ptr.is_null() {
                // SAFETY: `wp.0` is the control's `HDC`, `ptr` points to live `DialogState`.
                let st = unsafe { &*ptr };
                let hdc = HDC(wp.0 as *mut core::ffi::c_void);
                unsafe {
                    SetBkMode(hdc, TRANSPARENT);
                    SetTextColor(hdc, COLORREF(rgb(28, 30, 34)));
                }
                return LRESULT(st.bg_brush.as_raw().0 as isize);
            }
            // SAFETY: Default handling.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        _ => {
            // SAFETY: Standard Win32 default message processing.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}

struct ModalHost {
    // Field drop order: `children` drop BEFORE `dialog` BEFORE `font` and `bg_brush`.
    children: Vec<OwnedWindow>,
    dialog: OwnedWindow,
    font: Font,
    bg_brush: Brush,
}

impl ModalHost {
    fn create(
        owner: HWND,
        dpi: u32,
        title: &str,
        client_w_96: i32,
        client_h_96: i32,
    ) -> Result<Self, WinError> {
        let class_name = WideCString::new(MODAL_DIALOG_CLASS)?;
        register_window_class(
            &class_name,
            Some(modal_dialog_wndproc),
            Default::default(),
            SharedCursor::arrow()?,
        )?;

        let cw = scale_for_dpi(client_w_96, dpi);
        let ch = scale_for_dpi(client_h_96, dpi);
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU | WINDOW_STYLE(DS_MODALFRAME as u32);
        let ex_style = WS_EX_DLGMODALFRAME;
        let (win_w, win_h) = adjust_window_rect_for_dpi(cw, ch, style, false, ex_style, dpi);

        let owner_rc = if !owner.is_invalid() {
            get_window_rect(owner)
        } else {
            RECT {
                left: 100,
                top: 100,
                right: 1100,
                bottom: 800,
            }
        };
        let x = owner_rc.left + ((owner_rc.right - owner_rc.left - win_w) / 2).max(0);
        let y = owner_rc.top + ((owner_rc.bottom - owner_rc.top - win_h) / 2).max(0);

        let title_w = WideCString::new(title)?;
        let dialog = OwnedWindow::create(&WindowSpec {
            ex_style,
            class_name: &class_name,
            title: &title_w,
            style,
            x,
            y,
            width: win_w,
            height: win_h,
            parent: (!owner.is_invalid()).then_some(owner),
            child_id: None,
            create_param: None,
        })?;

        let face = WideCString::new("Segoe UI")?;
        let font = Font::create_ui(scale_for_dpi(13, dpi), 400, &face)?;
        let bg_brush = Brush::solid(rgb(240, 240, 240))?;
        Ok(Self {
            children: Vec::new(),
            dialog,
            font,
            bg_brush,
        })
    }

    fn add_label(
        &mut self,
        text: &WideCStr,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> Result<(), WinError> {
        let cls = WideCString::new("STATIC")?;
        let child = OwnedWindow::create(&WindowSpec {
            ex_style: WINDOW_EX_STYLE::default(),
            class_name: &cls,
            title: text,
            style: WS_CHILD | WS_VISIBLE,
            x,
            y,
            width: w,
            height: h,
            parent: Some(self.dialog.hwnd()),
            child_id: None,
            create_param: None,
        })?;
        set_control_font(child.hwnd(), self.font.as_raw());
        self.children.push(child);
        Ok(())
    }

    fn add_checkbox(
        &mut self,
        id: usize,
        label: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> Result<HWND, WinError> {
        let cls = WideCString::new("BUTTON")?;
        let title = WideCString::new(label)?;
        let child = OwnedWindow::create(&WindowSpec {
            ex_style: WINDOW_EX_STYLE::default(),
            class_name: &cls,
            title: &title,
            style: WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            x,
            y,
            width: w,
            height: h,
            parent: Some(self.dialog.hwnd()),
            child_id: Some(id),
            create_param: None,
        })?;
        set_control_font(child.hwnd(), self.font.as_raw());
        let hwnd = child.hwnd();
        self.children.push(child);
        Ok(hwnd)
    }

    #[allow(clippy::too_many_arguments)]
    fn add_button(
        &mut self,
        id: usize,
        label: &str,
        is_default: bool,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> Result<HWND, WinError> {
        let cls = WideCString::new("BUTTON")?;
        let title = WideCString::new(label)?;
        let btn_style = if is_default {
            BS_DEFPUSHBUTTON as u32
        } else {
            BS_PUSHBUTTON as u32
        };
        let child = OwnedWindow::create(&WindowSpec {
            ex_style: WINDOW_EX_STYLE::default(),
            class_name: &cls,
            title: &title,
            style: WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(btn_style),
            x,
            y,
            width: w,
            height: h,
            parent: Some(self.dialog.hwnd()),
            child_id: Some(id),
            create_param: None,
        })?;
        set_control_font(child.hwnd(), self.font.as_raw());
        let hwnd = child.hwnd();
        self.children.push(child);
        Ok(hwnd)
    }

    fn add_edit(
        &mut self,
        id: usize,
        initial: &WideCStr,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> Result<HWND, WinError> {
        let cls = WideCString::new("EDIT")?;
        let child = OwnedWindow::create(&WindowSpec {
            ex_style: WINDOW_EX_STYLE::default(),
            class_name: &cls,
            title: initial,
            style: WS_CHILD
                | WS_VISIBLE
                | WS_BORDER
                | WS_TABSTOP
                | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            x,
            y,
            width: w,
            height: h,
            parent: Some(self.dialog.hwnd()),
            child_id: Some(id),
            create_param: None,
        })?;
        set_control_font(child.hwnd(), self.font.as_raw());
        let hwnd = child.hwnd();
        self.children.push(child);
        Ok(hwnd)
    }

    fn run_modal(&self, owner: HWND, default_id: usize, focus_hwnd: HWND) -> usize {
        let _owner_guard = OwnerDisableGuard::lock(owner);
        let state = DialogState {
            done: Cell::new(false),
            clicked_id: Cell::new(IDCANCEL.0 as usize),
            default_id,
            bg_brush: &self.bg_brush,
        };
        set_window_user_data(
            self.dialog.hwnd(),
            (&state as *const DialogState<'_>) as isize,
        );
        let _ud_guard = UserDataGuard(self.dialog.hwnd());

        self.dialog.show();
        set_foreground_window(self.dialog.hwnd());
        if !focus_hwnd.is_invalid() {
            set_focus(focus_hwnd);
        }
        run_modal_dialog_loop(self.dialog.hwnd(), &state.done);
        state.clicked_id.get()
    }
}

// =================================================================================================
// Public modal dialogs
// =================================================================================================

/// Native conflict dialog: Overwrite, Skip, Rename, Cancel + "Apply to all".
pub fn show_conflict_dialog(
    owner: HWND,
    dpi: u32,
    src_name: &[u16],
    dst_display: &[u16],
    src_is_dir: bool,
    dst_is_dir: bool,
) -> ConflictDecision {
    const ID_OVERWRITE: usize = 101;
    const ID_SKIP: usize = 102;
    const ID_RENAME: usize = 103;
    const ID_CANCEL_BTN: usize = 104;
    const ID_APPLY_ALL: usize = 50; // < 100 so toggling checkbox does NOT close dialog!

    let title = if src_is_dir {
        "Folder Conflict"
    } else {
        "File Conflict"
    };
    let s = |v: i32| scale_for_dpi(v, dpi);
    let Ok(mut host) = ModalHost::create(owner, dpi, title, 450, 178) else {
        return ConflictDecision {
            choice: ConflictChoice::Cancel,
            apply_to_all: false,
        };
    };

    let msg = format!(
        "The destination already contains \"{}\":\r\n{}\r\n\r\nChoose how to resolve this conflict:",
        String::from_utf16_lossy(src_name),
        String::from_utf16_lossy(dst_display)
    );
    if let Ok(msg_w) = WideCString::new(&msg) {
        let _ = host.add_label(&msg_w, s(14), s(14), s(422), s(82));
    }

    let chk_hwnd = host
        .add_checkbox(
            ID_APPLY_ALL,
            "Apply to all conflicts in this operation",
            s(14),
            s(102),
            s(360),
            s(22),
        )
        .unwrap_or_default();

    let btn_y = s(134);
    let btn_w = s(96);
    let btn_h = s(28);
    let gap = s(10);
    let x0 = s(14);

    let overwrite_h = host
        .add_button(ID_OVERWRITE, "&Overwrite", false, x0, btn_y, btn_w, btn_h)
        .unwrap_or_default();
    if src_is_dir != dst_is_dir && !overwrite_h.is_invalid() {
        enable_window(overwrite_h, false);
    }
    let skip_h = host
        .add_button(
            ID_SKIP,
            "&Skip",
            true,
            x0 + (btn_w + gap),
            btn_y,
            btn_w,
            btn_h,
        )
        .unwrap_or_default();
    let _ = host.add_button(
        ID_RENAME,
        "&Rename",
        false,
        x0 + 2 * (btn_w + gap),
        btn_y,
        btn_w,
        btn_h,
    );
    let _ = host.add_button(
        ID_CANCEL_BTN,
        "Cancel",
        false,
        x0 + 3 * (btn_w + gap),
        btn_y,
        btn_w,
        btn_h,
    );

    let clicked = host.run_modal(owner, ID_SKIP, skip_h);
    let apply_to_all = !chk_hwnd.is_invalid() && is_checkbox_checked(chk_hwnd);
    let choice = match clicked {
        ID_OVERWRITE => ConflictChoice::Overwrite,
        ID_SKIP => ConflictChoice::Skip,
        ID_RENAME => ConflictChoice::Rename,
        _ => ConflictChoice::Cancel,
    };
    ConflictDecision {
        choice,
        apply_to_all,
    }
}

/// Native read-only confirmation dialog: Yes (clear attribute), No (skip, default), Cancel + Apply all.
pub fn show_readonly_dialog(
    owner: HWND,
    dpi: u32,
    item_display: &[u16],
    is_delete: bool,
) -> ReadOnlyDecision {
    const ID_YES_BTN: usize = 101;
    const ID_NO_BTN: usize = 102;
    const ID_CANCEL_BTN: usize = 103;
    const ID_APPLY_ALL: usize = 50;

    let s = |v: i32| scale_for_dpi(v, dpi);
    let Ok(mut host) = ModalHost::create(owner, dpi, "Read-Only Item", 430, 166) else {
        return ReadOnlyDecision {
            clear_readonly: false,
            apply_to_all: false,
            cancel: true,
        };
    };

    let verb = if is_delete { "delete" } else { "overwrite" };
    let msg = format!(
        "This item is marked read-only:\r\n{}\r\n\r\nClear the read-only attribute and {verb} it?",
        String::from_utf16_lossy(item_display)
    );
    if let Ok(msg_w) = WideCString::new(&msg) {
        let _ = host.add_label(&msg_w, s(14), s(14), s(402), s(72));
    }

    let chk_hwnd = host
        .add_checkbox(
            ID_APPLY_ALL,
            "Apply to all read-only items",
            s(14),
            s(92),
            s(320),
            s(22),
        )
        .unwrap_or_default();

    let btn_y = s(124);
    let btn_w = s(96);
    let btn_h = s(28);
    let gap = s(10);
    let x0 = s(112);

    let _ = host.add_button(ID_YES_BTN, "&Yes", false, x0, btn_y, btn_w, btn_h);
    let no_h = host
        .add_button(
            ID_NO_BTN,
            "&No (Skip)",
            true,
            x0 + btn_w + gap,
            btn_y,
            btn_w,
            btn_h,
        )
        .unwrap_or_default();
    let _ = host.add_button(
        ID_CANCEL_BTN,
        "Cancel",
        false,
        x0 + 2 * (btn_w + gap),
        btn_y,
        btn_w,
        btn_h,
    );

    let clicked = host.run_modal(owner, ID_NO_BTN, no_h);
    let apply_to_all = !chk_hwnd.is_invalid() && is_checkbox_checked(chk_hwnd);
    match clicked {
        ID_YES_BTN => ReadOnlyDecision {
            clear_readonly: true,
            apply_to_all,
            cancel: false,
        },
        ID_NO_BTN => ReadOnlyDecision {
            clear_readonly: false,
            apply_to_all,
            cancel: false,
        },
        _ => ReadOnlyDecision {
            clear_readonly: false,
            apply_to_all: false,
            cancel: true,
        },
    }
}

/// Native Recycle Bin pre-check dialog (§3.2): Skip is the default; user must explicitly choose
/// "Delete permanently" for items that cannot go to the Recycle Bin.
pub fn show_non_recyclable_dialog(
    owner: HWND,
    dpi: u32,
    items: &[Vec<u16>],
) -> NonRecyclableDecision {
    const ID_SKIP: usize = 101;
    const ID_PERM: usize = 102;
    const ID_CANCEL_BTN: usize = 103;

    let s = |v: i32| scale_for_dpi(v, dpi);
    let Ok(mut host) = ModalHost::create(owner, dpi, "Cannot Move to Recycle Bin", 470, 210) else {
        return NonRecyclableDecision::Cancel;
    };

    let mut preview = String::new();
    for item in items.iter().take(5) {
        preview.push_str("  - ");
        preview.push_str(&String::from_utf16_lossy(item));
        preview.push_str("\r\n");
    }
    if items.len() > 5 {
        preview.push_str(&format!("  ... and {} more\r\n", items.len() - 5));
    }
    let noun = if items.len() == 1 { "item" } else { "items" };
    let msg = format!(
        "These {} {noun} cannot go to the Recycle Bin:\r\n{preview}\r\nSkip them, or delete them permanently?",
        items.len()
    );
    if let Ok(msg_w) = WideCString::new(&msg) {
        let _ = host.add_label(&msg_w, s(14), s(14), s(442), s(142));
    }

    let btn_y = s(166);
    let btn_h = s(28);
    let gap = s(10);
    let skip_w = s(112);
    let perm_w = s(148);
    let cancel_w = s(84);
    let x0 = s(470 - 14) - cancel_w - gap - perm_w - gap - skip_w;

    let skip_h = host
        .add_button(ID_SKIP, "&Skip them", true, x0, btn_y, skip_w, btn_h)
        .unwrap_or_default();
    let _ = host.add_button(
        ID_PERM,
        "&Delete permanently",
        false,
        x0 + skip_w + gap,
        btn_y,
        perm_w,
        btn_h,
    );
    let _ = host.add_button(
        ID_CANCEL_BTN,
        "Cancel",
        false,
        x0 + skip_w + gap + perm_w + gap,
        btn_y,
        cancel_w,
        btn_h,
    );

    match host.run_modal(owner, ID_SKIP, skip_h) {
        ID_SKIP => NonRecyclableDecision::SkipAll,
        ID_PERM => NonRecyclableDecision::DeletePermanently,
        _ => NonRecyclableDecision::Cancel,
    }
}

/// Native "New Folder" input dialog returning the trimmed UTF-16 folder name if accepted.
pub fn show_new_folder_dialog(owner: HWND, dpi: u32, initial_name: &[u16]) -> Option<Vec<u16>> {
    const ID_CREATE: usize = 101;
    const ID_CANCEL_BTN: usize = 102;
    const ID_EDIT: usize = 51;

    let s = |v: i32| scale_for_dpi(v, dpi);
    let mut host = ModalHost::create(owner, dpi, "New Folder", 380, 122).ok()?;
    if let Ok(lbl) = WideCString::new("Folder name:") {
        let _ = host.add_label(&lbl, s(14), s(14), s(352), s(20));
    }
    let init_w = WideCString::from_utf16(initial_name)
        .unwrap_or_else(|_| WideCString::new("New folder").unwrap_or_else(|_| unreachable!()));
    let edit_h = host
        .add_edit(ID_EDIT, &init_w, s(14), s(38), s(352), s(24))
        .ok()?;
    set_edit_selection(edit_h, 0, -1);

    let btn_y = s(78);
    let btn_w = s(92);
    let btn_h = s(28);
    let gap = s(10);
    let x0 = s(380 - 14) - 2 * btn_w - gap;
    let _ = host.add_button(ID_CREATE, "&Create", true, x0, btn_y, btn_w, btn_h);
    let _ = host.add_button(
        ID_CANCEL_BTN,
        "Cancel",
        false,
        x0 + btn_w + gap,
        btn_y,
        btn_w,
        btn_h,
    );

    let clicked = host.run_modal(owner, ID_CREATE, edit_h);
    if clicked != ID_CREATE {
        return None;
    }
    let text = get_window_text_utf16(edit_h);
    if text.is_empty() { None } else { Some(text) }
}

/// Native "Save Folder Set" input dialog returning the trimmed UTF-8 folder set name if accepted.
pub fn show_save_folder_set_dialog(owner: HWND, dpi: u32, initial_name: &str) -> Option<String> {
    const ID_SAVE: usize = 101;
    const ID_CANCEL_BTN: usize = 102;
    const ID_EDIT: usize = 51;

    let s = |v: i32| scale_for_dpi(v, dpi);
    let mut host = ModalHost::create(owner, dpi, "Save Folder Set", 380, 122).ok()?;
    if let Ok(lbl) = WideCString::new("Folder set name:") {
        let _ = host.add_label(&lbl, s(14), s(14), s(352), s(20));
    }
    let init_w = WideCString::new(initial_name)
        .unwrap_or_else(|_| WideCString::new("Set 1").unwrap_or_else(|_| unreachable!()));
    let edit_h = host
        .add_edit(ID_EDIT, &init_w, s(14), s(38), s(352), s(24))
        .ok()?;
    set_edit_selection(edit_h, 0, -1);

    let btn_y = s(78);
    let btn_w = s(92);
    let btn_h = s(28);
    let gap = s(10);
    let x0 = s(380 - 14) - 2 * btn_w - gap;
    let _ = host.add_button(ID_SAVE, "&Save", true, x0, btn_y, btn_w, btn_h);
    let _ = host.add_button(
        ID_CANCEL_BTN,
        "Cancel",
        false,
        x0 + btn_w + gap,
        btn_y,
        btn_w,
        btn_h,
    );

    let clicked = host.run_modal(owner, ID_SAVE, edit_h);
    if clicked != ID_SAVE {
        return None;
    }
    let text = String::from_utf16_lossy(&get_window_text_utf16(edit_h));
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qx_core::file_ops::{
        CLEANUP_UNCERTAIN_OP, FailedItem, FileOpReport, OpKind, classify_recycle_results,
    };
    use qx_win::shell_ops::{ReplacedRecycleItem, ShellDeleteEvent, ShellRecycleResult};

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn report(kind: OpKind) -> FileOpReport {
        FileOpReport {
            op_id: 1,
            kind,
            cancelled: false,
            succeeded: 0,
            items_total: 1,
            skipped: Vec::new(),
            partial_moves: Vec::new(),
            failed: Vec::new(),
            recycle: None,
            unmoved_created_copies: Vec::new(),
            dst_display: None,
        }
    }

    fn summary_text(b: &FileOpBanner) -> String {
        match b {
            FileOpBanner::Summary {
                text, is_warning, ..
            } => {
                assert!(*is_warning);
                String::from_utf16_lossy(text)
            }
            _ => panic!("expected a visible warning summary"),
        }
    }

    /// A replacement the shell recycled stays on screen with what happened and where both are.
    #[test]
    fn banner_shows_recycled_replacement_and_where_the_original_is() {
        let shell = ShellRecycleResult {
            events: vec![ShellDeleteEvent {
                item_path: Some(w(r"C:\d\victim.txt")),
                hr: 0,
                newly_created_present: true,
                newly_created_path: Some(w(r"C:\$Recycle.Bin\S-1\$RAB12.txt")),
            }],
            parse_failures: Vec::new(),
            identity_mismatches: Vec::new(),
            replaced_after_check: vec![ReplacedRecycleItem {
                path: w(r"C:\d\victim.txt"),
                recycled_as: Some(w(r"C:\$Recycle.Bin\S-1\$RAB12.txt")),
                original_now_at: Some(w(r"C:\d\aside.txt")),
            }],
            ..Default::default()
        };
        let mut rep = report(OpKind::RecycleBinDelete);
        rep.recycle = Some(classify_recycle_results(1, 0, 0, 0, &shell));
        let text = summary_text(&banner_from_report(rep));
        assert!(text.contains(r"C:\d\victim.txt was replaced"), "{text}");
        assert!(text.contains(r"$RAB12.txt"), "{text}");
        assert!(text.contains(r"now at C:\d\aside.txt"), "{text}");
    }

    /// A keep link that could not be removed, and an item whose outcome is unknown, are named.
    /// Only a verified spare name gets delete advice: a keep link the file could not be put back
    /// from is "your file, keep it", and an unverified name gets no advice (round 6, item 2).
    #[test]
    fn banner_names_leftover_guard_and_uncertain_item() {
        let shell = ShellRecycleResult {
            uncertain: vec![w(r"C:\d\big.bin")],
            guards_left: vec![w(r"C:\d\~qx-keep-1-0.tmp")],
            guards_only_copy: vec![w(r"C:\d\~qx-keep-1-1.tmp")],
            unverified_names: vec![w(r"C:\d\~qx-keep-1-2.tmp")],
            ..Default::default()
        };
        let acc = classify_recycle_results(1, 0, 0, 0, &shell);
        assert_eq!(acc.not_reached, 0);
        let mut rep = report(OpKind::RecycleBinDelete);
        rep.recycle = Some(acc);
        let text = summary_text(&banner_from_report(rep));
        assert!(
            text.contains(r"Outcome unknown: 1 (C:\d\big.bin)"),
            "{text}"
        );
        let sentence = |name: &str| {
            text.split(". ")
                .find(|s| s.contains(name))
                .unwrap_or_else(|| panic!("{name} missing: {text}"))
                .to_string()
        };
        assert!(
            sentence("keep-1-0").contains("could not be removed"),
            "{text}"
        );
        assert_eq!(text.matches("delete it yourself").count(), 1, "{text}");
        assert!(
            text.contains(r"C:\d\~qx-keep-1-1.tmp. This is your file; keep it."),
            "{text}"
        );
        assert!(!sentence("keep-1-1").contains("delete"), "{text}");
        assert!(!sentence("keep-1-2").contains("delete"), "{text}");
        assert!(text.contains("unverified"), "{text}");
    }

    /// A cleanup copy whose delete mark could not be cleared is named in the banner.
    #[test]
    fn banner_names_uncertain_cleanup_copy() {
        let mut rep = report(OpKind::PermanentDelete);
        rep.failed.push(FailedItem {
            path: r"D:\dst\copy.txt".to_string(),
            op: CLEANUP_UNCERTAIN_OP,
            code: 5,
        });
        let text = summary_text(&banner_from_report(rep));
        assert!(text.contains(r"D:\dst\copy.txt"), "{text}");
        assert!(text.contains("may still disappear"), "{text}");
        assert!(!text.contains("Failed:"), "{text}");
    }
}

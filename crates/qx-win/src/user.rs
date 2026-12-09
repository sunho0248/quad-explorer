//! RAII wrappers for USER handles (`OwnedWindow`, `Menu`, `Icon`, `TimerGuard`) and safe Win32 UI helpers.

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{EM_SETSEL, NMHDR, SetScrollInfo};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, ReleaseCapture, SetCapture, SetFocus,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BeginDeferWindowPos, CallWindowProcW, CheckMenuRadioItem, CreateMenu,
    CreatePopupMenu, CreateWindowExW, DeferWindowPos, DestroyIcon, DestroyMenu, DestroyWindow,
    DispatchMessageW, EndDeferWindowPos, GWLP_USERDATA, GWLP_WNDPROC, GetClientRect, GetMenu,
    GetMessageW, GetScrollInfo, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, HCURSOR,
    HICON, HMENU, IDC_ARROW, IDC_SIZEALL, IDC_SIZENS, IDC_SIZEWE, IsWindow, KillTimer, LoadCursorW,
    MF_BYCOMMAND, MF_POPUP, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage,
    RegisterClassW, SB_VERT, SCROLLINFO, SIF_PAGE, SIF_POS, SIF_RANGE, SIF_TRACKPOS, SW_HIDE,
    SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetCursor, SetMenu, SetTimer,
    SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_NOTIFY, WM_SETFONT, WNDCLASSW, WNDPROC,
};
use windows::core::PCWSTR;

use crate::{WideCStr, WinError};

/// Shared system cursor (never owned, never destroyed).
#[derive(Debug, Clone, Copy)]
pub struct SharedCursor(HCURSOR);

impl SharedCursor {
    pub fn arrow() -> Result<Self, WinError> {
        // SAFETY: `LoadCursorW` with `None` loads a standard shared cursor.
        let h = unsafe { LoadCursorW(None, IDC_ARROW) }.map_err(|e| WinError::from_windows(&e))?;
        Ok(Self(h))
    }

    pub fn size_we() -> Result<Self, WinError> {
        let h = unsafe { LoadCursorW(None, IDC_SIZEWE) }.map_err(|e| WinError::from_windows(&e))?;
        Ok(Self(h))
    }

    pub fn size_ns() -> Result<Self, WinError> {
        let h = unsafe { LoadCursorW(None, IDC_SIZENS) }.map_err(|e| WinError::from_windows(&e))?;
        Ok(Self(h))
    }

    pub fn size_all() -> Result<Self, WinError> {
        let h =
            unsafe { LoadCursorW(None, IDC_SIZEALL) }.map_err(|e| WinError::from_windows(&e))?;
        Ok(Self(h))
    }

    pub fn as_raw(self) -> HCURSOR {
        self.0
    }

    pub fn activate(self) {
        // SAFETY: `self.0` is a valid shared system cursor.
        unsafe {
            SetCursor(Some(self.0));
        }
    }
}

/// Owning wrapper for a Win32 `HICON` (`DestroyIcon`).
pub struct Icon {
    raw: HICON,
}

// SAFETY: an HICON is a process-wide USER handle usable from any thread; `Icon` owns it
// exclusively, so moving it (e.g. from the shell thread to the UI thread) is sound.
unsafe impl Send for Icon {}

impl Icon {
    /// # Safety
    /// `raw` must be a valid, non-shared `HICON` created by the caller.
    pub unsafe fn from_raw(raw: HICON) -> Result<Self, WinError> {
        if raw.is_invalid() {
            return Err(WinError::last());
        }
        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::ICONS);
        Ok(Self { raw })
    }

    pub fn as_raw(&self) -> HICON {
        self.raw
    }
}

impl Drop for Icon {
    #[allow(clippy::disallowed_methods)] // Icon is the sole owner of DestroyIcon.
    fn drop(&mut self) {
        // SAFETY: `self.raw` is exclusively owned.
        let _ = unsafe { DestroyIcon(self.raw) };
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::ICONS);
    }
}

/// Owning wrapper for a Win32 `HMENU` (`DestroyMenu`).
///
/// Tracks attached submenus so every `HMENU` in the tree is accounted for by debug counters
/// while calling `DestroyMenu` only on unattached roots (Win32 destroys attached submenus and
/// window-attached menu bars automatically).
pub struct Menu {
    raw: HMENU,
    owned_by_parent: bool,
    children: Vec<Menu>,
}

impl Menu {
    pub fn new_bar() -> Result<Self, WinError> {
        // SAFETY: `CreateMenu` has no preconditions.
        let raw = unsafe { CreateMenu() }.map_err(|e| WinError::from_windows(&e))?;
        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::MENUS);
        Ok(Self {
            raw,
            owned_by_parent: false,
            children: Vec::new(),
        })
    }

    pub fn new_popup() -> Result<Self, WinError> {
        // SAFETY: `CreatePopupMenu` has no preconditions.
        let raw = unsafe { CreatePopupMenu() }.map_err(|e| WinError::from_windows(&e))?;
        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::MENUS);
        Ok(Self {
            raw,
            owned_by_parent: false,
            children: Vec::new(),
        })
    }

    pub fn append_string(&mut self, id: usize, label: &WideCStr) -> Result<(), WinError> {
        // SAFETY: `self.raw` is valid and `label` is validated NUL-terminated UTF-16.
        unsafe { AppendMenuW(self.raw, MF_STRING, id, label.as_pcwstr()) }
            .map_err(|e| WinError::from_windows(&e))
    }

    pub fn append_disabled_string(&mut self, id: usize, label: &WideCStr) -> Result<(), WinError> {
        use windows::Win32::UI::WindowsAndMessaging::MF_GRAYED;
        // SAFETY: `self.raw` is valid and `label` is validated NUL-terminated UTF-16.
        unsafe { AppendMenuW(self.raw, MF_STRING | MF_GRAYED, id, label.as_pcwstr()) }
            .map_err(|e| WinError::from_windows(&e))
    }

    /// Displays this popup menu at screen coordinates `(screen_x, screen_y)` and returns the
    /// chosen command ID, or `None` if dismissed without choosing.
    pub fn track_popup(&self, owner: HWND, screen_x: i32, screen_y: i32) -> Option<usize> {
        use windows::Win32::UI::WindowsAndMessaging::{
            SetForegroundWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx,
        };
        // SAFETY: Bring owner to foreground so menu dismisses cleanly on outside click.
        unsafe {
            let _ = SetForegroundWindow(owner);
        }
        // SAFETY: `self.raw` and `owner` are valid handles; `TPM_RETURNCMD` returns selected ID.
        let res = unsafe {
            TrackPopupMenuEx(
                self.raw,
                (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
                screen_x,
                screen_y,
                owner,
                None,
            )
        };
        let cmd = res.0 as usize;
        if cmd == 0 { None } else { Some(cmd) }
    }

    pub fn append_separator(&mut self) -> Result<(), WinError> {
        // SAFETY: `self.raw` is valid.
        unsafe { AppendMenuW(self.raw, MF_SEPARATOR, 0, PCWSTR::null()) }
            .map_err(|e| WinError::from_windows(&e))
    }

    pub fn append_popup(&mut self, mut submenu: Menu, label: &WideCStr) -> Result<(), WinError> {
        // SAFETY: Both `self.raw` and `submenu.raw` are valid menus; `label` is validated NUL-terminated.
        unsafe {
            AppendMenuW(
                self.raw,
                MF_POPUP,
                submenu.raw.0 as usize,
                label.as_pcwstr(),
            )
        }
        .map_err(|e| WinError::from_windows(&e))?;
        // Parent menu now owns the Win32 destruction of `submenu`.
        submenu.owned_by_parent = true;
        self.children.push(submenu);
        Ok(())
    }

    pub fn check_radio_item(&self, first_id: u32, last_id: u32, check_id: u32) {
        // SAFETY: `self.raw` is valid.
        let _ = unsafe {
            windows::Win32::UI::WindowsAndMessaging::CheckMenuRadioItem(
                self.raw,
                first_id,
                last_id,
                check_id,
                MF_BYCOMMAND.0,
            )
        };
    }

    pub fn as_raw(&self) -> HMENU {
        self.raw
    }

    fn mark_owned_by_window(&mut self) {
        self.owned_by_parent = true;
    }

    fn mark_detached_from_window(&mut self) {
        self.owned_by_parent = false;
    }
}

impl Drop for Menu {
    #[allow(clippy::disallowed_methods)] // Menu is the sole owner of DestroyMenu.
    fn drop(&mut self) {
        if !self.owned_by_parent {
            // SAFETY: `self.raw` is an unattached menu root exclusively owned by `self`.
            let _ = unsafe { DestroyMenu(self.raw) };
        }
        // Children drop automatically after `self.raw` is destroyed (their `owned_by_parent` is true,
        // so they only decrement the debug counter without double-destroying).
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::MENUS);
    }
}

/// Parameters for creating a Win32 window wrapped in `OwnedWindow`.
pub struct WindowSpec<'a> {
    pub ex_style: WINDOW_EX_STYLE,
    pub class_name: &'a WideCStr,
    pub title: &'a WideCStr,
    pub style: WINDOW_STYLE,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub parent: Option<HWND>,
    pub child_id: Option<usize>,
    pub create_param: Option<*const core::ffi::c_void>,
}

/// Owning wrapper for a Win32 `HWND` (`DestroyWindow` on drop if still alive).
pub struct OwnedWindow {
    hwnd: HWND,
    attached_menu: Option<Menu>,
}

impl OwnedWindow {
    /// Creates a Win32 window and tracks it with debug live counters.
    pub fn create(spec: &WindowSpec<'_>) -> Result<Self, WinError> {
        // SAFETY: `GetModuleHandleW(None)` returns the current executable's HINSTANCE.
        let inst = unsafe { GetModuleHandleW(None) }.map_err(|e| WinError::from_windows(&e))?;
        let menu_or_id = spec.child_id.map(|id| HMENU(id as *mut core::ffi::c_void));
        // SAFETY: `spec.class_name` and `spec.title` are validated NUL-terminated UTF-16.
        let hwnd = unsafe {
            CreateWindowExW(
                spec.ex_style,
                spec.class_name.as_pcwstr(),
                spec.title.as_pcwstr(),
                spec.style,
                spec.x,
                spec.y,
                spec.width,
                spec.height,
                spec.parent,
                menu_or_id,
                Some(inst.into()),
                spec.create_param,
            )
        }
        .map_err(|e| WinError::from_windows(&e))?;

        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::WINDOWS);

        Ok(Self {
            hwnd,
            attached_menu: None,
        })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Attaches a menu bar to this top-level window.
    ///
    /// Win32 `SetMenu` detaches any previous menu without destroying it; after `SetMenu` succeeds,
    /// we reclaim ownership of the detached previous menu and immediately destroy it via `Drop`.
    pub fn set_menu(&mut self, mut menu: Menu) -> Result<(), WinError> {
        // SAFETY: `self.hwnd` and `menu.as_raw()` are valid.
        unsafe { SetMenu(self.hwnd, Some(menu.as_raw())) }
            .map_err(|e| WinError::from_windows(&e))?;
        menu.mark_owned_by_window();
        if let Some(mut old) = self.attached_menu.replace(menu) {
            old.mark_detached_from_window();
            drop(old);
        }
        Ok(())
    }

    pub fn attached_menu(&self) -> Option<&Menu> {
        self.attached_menu.as_ref()
    }

    pub fn show(&self) {
        // SAFETY: `self.hwnd` is valid.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
        }
    }

    pub fn show_maximized(&self) {
        // SAFETY: `self.hwnd` is valid.
        unsafe {
            let _ = ShowWindow(
                self.hwnd,
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWMAXIMIZED,
            );
        }
    }

    pub fn set_visible(&self, visible: bool) {
        // SAFETY: `self.hwnd` is valid.
        unsafe {
            let _ = ShowWindow(self.hwnd, if visible { SW_SHOW } else { SW_HIDE });
        }
    }

    /// Sets the window's font (`WM_SETFONT`). Caller must ensure `font` outlives the window or
    /// is replaced before dropping.
    pub fn set_font(&self, font: &crate::Font) {
        // SAFETY: `self.hwnd` and `font.as_raw()` are valid.
        unsafe {
            let _ = SendMessageW(
                self.hwnd,
                WM_SETFONT,
                Some(WPARAM(font.as_raw().0 as usize)),
                Some(LPARAM(1)),
            );
        }
    }

    /// Sets window text (e.g. an `EDIT` control's contents) via `SetWindowTextW`.
    pub fn set_text(&self, text: &WideCStr) {
        // SAFETY: `self.hwnd` is valid and `text` is validated NUL-terminated UTF-16.
        let _ = unsafe { SetWindowTextW(self.hwnd, text.as_pcwstr()) };
    }

    /// Reads window text (e.g. from an `EDIT` control) as UTF-16 without trailing NUL.
    pub fn get_text_utf16(&self) -> Vec<u16> {
        get_window_text_utf16(self.hwnd)
    }

    /// Selects all text in an `EDIT` control (`EM_SETSEL(0, -1)`).
    pub fn select_all_text(&self) {
        // SAFETY: `self.hwnd` is a valid EDIT window handle.
        unsafe {
            let _ = SendMessageW(self.hwnd, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
        }
    }

    pub fn set_bounds(&self, rc: RECT) {
        let w = (rc.right - rc.left).max(0);
        let h = (rc.bottom - rc.top).max(0);
        // SAFETY: `self.hwnd` is valid.
        let _ = unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                rc.left,
                rc.top,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
    }

    pub fn invalidate(&self) {
        invalidate_rect(self.hwnd, None);
    }
}

impl Drop for OwnedWindow {
    #[allow(clippy::disallowed_methods)] // OwnedWindow is the sole owner of DestroyWindow.
    fn drop(&mut self) {
        // SAFETY: Check `IsWindow` in case Windows already destroyed this HWND (e.g. parent closed).
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
        // `self.attached_menu` drops now (its `owned_by_parent` is true, so it only decrements
        // the menu counter without double-destroying the menu already destroyed by `DestroyWindow`).
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::WINDOWS);
    }
}

/// RAII guard for a Win32 window timer (`SetTimer` / `KillTimer`).
pub struct TimerGuard {
    hwnd: HWND,
    id: usize,
}

impl TimerGuard {
    pub fn start(hwnd: HWND, id: usize, interval_ms: u32) -> Result<Self, WinError> {
        // SAFETY: `hwnd` is valid and no callback proc is used (WM_TIMER goes to wndproc).
        let res = unsafe { SetTimer(Some(hwnd), id, interval_ms, None) };
        if res == 0 {
            return Err(WinError::last());
        }
        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::TIMERS);
        Ok(Self { hwnd, id })
    }
}

impl Drop for TimerGuard {
    fn drop(&mut self) {
        // SAFETY: Safe even if window was already destroyed; `KillTimer` simply returns false.
        let _ = unsafe { KillTimer(Some(self.hwnd), self.id) };
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::TIMERS);
    }
}

/// Enables Per-Monitor-V2 DPI awareness for the process (best-effort fallback if manifest sets it).
pub fn set_process_dpi_aware_v2() {
    // SAFETY: Standard process-wide DPI configuration call.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// Registers a Win32 window class. Succeeds cleanly if the class is already registered.
pub fn register_window_class(
    class_name: &WideCStr,
    wndproc: WNDPROC,
    style: windows::Win32::UI::WindowsAndMessaging::WNDCLASS_STYLES,
    cursor: SharedCursor,
) -> Result<(), WinError> {
    // SAFETY: `GetModuleHandleW(None)` returns current HINSTANCE.
    let inst = unsafe { GetModuleHandleW(None) }.map_err(|e| WinError::from_windows(&e))?;
    let wc = WNDCLASSW {
        style,
        lpfnWndProc: wndproc,
        hInstance: inst.into(),
        hCursor: cursor.as_raw(),
        lpszClassName: class_name.as_pcwstr(),
        ..Default::default()
    };
    // SAFETY: `class_name` is validated NUL-terminated UTF-16.
    let atom = unsafe { RegisterClassW(&wc) };
    if atom == 0 {
        let err = WinError::last();
        // ERROR_CLASS_ALREADY_EXISTS (1410) is benign in tests/repeated init.
        if err.code() != 1410 {
            return Err(err);
        }
    }
    Ok(())
}

pub fn get_dpi_for_window(hwnd: HWND) -> u32 {
    // SAFETY: `GetDpiForWindow` returns 0 on failure; fallback to 96.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 { 96 } else { dpi }
}

/// Scales a 96-DPI pixel measurement to `dpi` with proper rounding.
#[inline]
pub const fn scale_for_dpi(px_at_96: i32, dpi: u32) -> i32 {
    ((px_at_96 as i64 * dpi as i64 + 48) / 96) as i32
}

pub fn adjust_window_rect_for_dpi(
    client_w: i32,
    client_h: i32,
    style: WINDOW_STYLE,
    has_menu: bool,
    ex_style: WINDOW_EX_STYLE,
    dpi: u32,
) -> (i32, i32) {
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: client_w,
        bottom: client_h,
    };
    // SAFETY: `rc` is a valid mutable stack RECT.
    let _ = unsafe { AdjustWindowRectExForDpi(&mut rc, style, has_menu, ex_style, dpi) };
    (rc.right - rc.left, rc.bottom - rc.top)
}

pub fn get_client_rect(hwnd: HWND) -> RECT {
    let mut rc = RECT::default();
    // SAFETY: `rc` is a valid mutable stack RECT.
    let _ = unsafe { GetClientRect(hwnd, &mut rc) };
    rc
}

pub fn invalidate_rect(hwnd: HWND, rc: Option<&RECT>) {
    // SAFETY: `hwnd` is a window handle; `rc` is either `None` or a valid RECT reference.
    let _ = unsafe { InvalidateRect(Some(hwnd), rc.map(|r| r as *const RECT), false) };
}

pub fn post_message(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> bool {
    // SAFETY: Posting an asynchronous message to `hwnd` does not re-enter `wndproc`.
    unsafe { PostMessageW(Some(hwnd), msg, wp, lp) }.is_ok()
}

pub fn post_quit_message(exit_code: i32) {
    // SAFETY: Standard Win32 quit signal for the current thread's message loop.
    unsafe { PostQuitMessage(exit_code) };
}

/// Safely reads ONLY the leading `NMHDR` from a `WM_NOTIFY` `lParam`, returning `None` if null.
///
/// Follows docs/architecture.md §1.3: callers must inspect `hwndFrom` and `code` before casting
/// `lParam` to any larger notification struct.
///
/// # Safety
/// `lparam` must be either 0 or a valid pointer to a Win32 `WM_NOTIFY` `NMHDR` struct for the
/// duration of this call.
pub unsafe fn decode_nmhdr(lparam: LPARAM) -> Option<NMHDR> {
    if lparam.0 == 0 {
        return None;
    }
    let ptr = lparam.0 as *const NMHDR;
    // SAFETY: Caller guarantees non-zero `lparam` comes from `WM_NOTIFY` and points to an `NMHDR`.
    Some(unsafe { *ptr })
}

/// Sends a `WM_NOTIFY` message synchronously to `parent` with a `#[repr(C)]` struct whose first
/// field is `NMHDR`.
///
/// # Safety
/// `T` must be `#[repr(C)]` with `NMHDR` as its first field. Caller must not hold any `RefCell`
/// borrow of parent/child window state across this call.
pub unsafe fn send_notify<T>(parent: HWND, id_from: usize, payload: &mut T) -> LRESULT {
    // SAFETY: `payload` points to a valid `T` starting with `NMHDR` for the duration of `SendMessageW`.
    unsafe {
        SendMessageW(
            parent,
            WM_NOTIFY,
            Some(WPARAM(id_from)),
            Some(LPARAM(payload as *mut T as isize)),
        )
    }
}

/// Updates a window's vertical scrollbar range, page size, and position.
pub fn set_vscroll_info(hwnd: HWND, max_pos: i32, page: u32, pos: i32) {
    let si = SCROLLINFO {
        cbSize: size_of::<SCROLLINFO>() as u32,
        fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
        nMin: 0,
        nMax: max_pos.max(0),
        nPage: page,
        nPos: pos.max(0),
        nTrackPos: 0,
    };
    // SAFETY: `si` is properly initialized with `cbSize`.
    unsafe {
        SetScrollInfo(hwnd, SB_VERT, &si, true);
    }
}

/// Reads the live thumb-track position (`nTrackPos`) during `SB_THUMBTRACK` / `SB_THUMBPOSITION`.
pub fn get_vscroll_track_pos(hwnd: HWND) -> i32 {
    let mut si = SCROLLINFO {
        cbSize: size_of::<SCROLLINFO>() as u32,
        fMask: SIF_TRACKPOS | SIF_POS,
        ..Default::default()
    };
    // SAFETY: `si` is properly initialized with `cbSize`.
    if unsafe { GetScrollInfo(hwnd, SB_VERT, &mut si) }.is_ok() {
        si.nTrackPos
    } else {
        0
    }
}

/// Repositions multiple child windows in one atomic DWM batch to prevent flicker.
pub fn defer_window_positions(items: &[(HWND, RECT)]) {
    if items.is_empty() {
        return;
    }
    // SAFETY: `BeginDeferWindowPos` / `DeferWindowPos` / `EndDeferWindowPos` are balanced.
    unsafe {
        if let Ok(mut hdwp) = BeginDeferWindowPos(items.len() as i32) {
            for &(hwnd, rc) in items {
                let w = (rc.right - rc.left).max(0);
                let h = (rc.bottom - rc.top).max(0);
                match DeferWindowPos(
                    hdwp,
                    hwnd,
                    None,
                    rc.left,
                    rc.top,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                ) {
                    Ok(next) => hdwp = next,
                    Err(_) => return,
                }
            }
            let _ = EndDeferWindowPos(hdwp);
        }
    }
}

pub fn set_capture(hwnd: HWND) {
    // SAFETY: `hwnd` is a valid window handle.
    unsafe {
        SetCapture(hwnd);
    }
}

pub fn release_capture() {
    // SAFETY: Releasing mouse capture has no preconditions.
    let _ = unsafe { ReleaseCapture() };
}

pub fn set_focus(hwnd: HWND) {
    // SAFETY: `hwnd` is a valid window handle.
    let _ = unsafe { SetFocus(Some(hwnd)) };
}

pub fn get_focus() -> Option<HWND> {
    // SAFETY: `GetFocus` has no preconditions.
    let h = unsafe { GetFocus() };
    if h.is_invalid() { None } else { Some(h) }
}

/// Reads a window's UTF-16 text (excluding trailing NUL).
pub fn get_window_text_utf16(hwnd: HWND) -> Vec<u16> {
    // SAFETY: `hwnd` is a valid window handle.
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return Vec::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    // SAFETY: `buf` has space for `len + 1` code units including NUL.
    let written = unsafe { GetWindowTextW(hwnd, &mut buf) };
    let actual = (written.max(0) as usize).min(buf.len());
    buf.truncate(actual);
    buf
}

/// Replaces `hwnd`'s window procedure with `new_proc` and stores `user_data` in `GWLP_USERDATA`,
/// returning the previous `WNDPROC` for forwarding via `call_window_proc`.
///
/// # Safety
/// `new_proc` must be a valid Win32 window procedure for the lifetime of `hwnd`.
pub unsafe fn subclass_window(
    hwnd: HWND,
    new_proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    user_data: isize,
) -> WNDPROC {
    // SAFETY: Caller guarantees `new_proc` is a valid WNDPROC for `hwnd`.
    unsafe {
        let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, user_data);
        let prev = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, new_proc as *const () as isize);
        if prev == 0 {
            None
        } else {
            Some(std::mem::transmute::<
                isize,
                unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
            >(prev))
        }
    }
}

/// Restores a previously saved `WNDPROC` on `hwnd` if it is still a live window.
///
/// # Safety
/// `orig` must be the original `WNDPROC` returned by `subclass_window` for `hwnd`.
pub unsafe fn restore_wndproc(
    hwnd: HWND,
    orig: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
) {
    // SAFETY: Check `IsWindow` before restoring `GWLP_WNDPROC`.
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, orig as *const () as isize);
        }
    }
}

/// Reads `GWLP_USERDATA` from `hwnd`.
pub fn get_window_user_data(hwnd: HWND) -> isize {
    // SAFETY: `hwnd` is a valid window handle.
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
}

/// Writes `GWLP_USERDATA` on `hwnd`.
pub fn set_window_user_data(hwnd: HWND, data: isize) {
    // SAFETY: `hwnd` is a valid window handle.
    unsafe {
        let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, data);
    }
}

/// Returns the bounding screen rectangle of `hwnd`.
pub fn get_window_rect(hwnd: HWND) -> RECT {
    let mut rc = RECT::default();
    // SAFETY: `rc` is a valid mutable stack RECT.
    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rc) };
    rc
}

/// Assigns `font` (`WM_SETFONT`) to a child control (`EDIT`, `BUTTON`, `STATIC`).
pub fn set_control_font(hwnd: HWND, font: windows::Win32::Graphics::Gdi::HFONT) {
    // SAFETY: `hwnd` is an owned child control and caller keeps `font` alive while assigned.
    unsafe {
        let _ = SendMessageW(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
    }
}

/// Selects range `start..end` inside an `EDIT` control (`end = -1` selects to end).
pub fn set_edit_selection(hwnd: HWND, start: usize, end: isize) {
    // SAFETY: `hwnd` is an owned EDIT control.
    unsafe {
        let _ = SendMessageW(hwnd, EM_SETSEL, Some(WPARAM(start)), Some(LPARAM(end)));
    }
}

/// Returns `true` if a Win32 checkbox control (`BUTTON` with `BS_AUTOCHECKBOX`) is checked.
pub fn is_checkbox_checked(hwnd: HWND) -> bool {
    const BM_GETCHECK: u32 = 0x00F0;
    const BST_CHECKED: isize = 1;
    // SAFETY: `hwnd` is a valid button control.
    unsafe { SendMessageW(hwnd, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0 == BST_CHECKED }
}

/// Runs a blocking modal dialog message loop using `IsDialogMessageW` until `done` becomes `true`.
///
/// If `WM_QUIT` arrives while modal, it is re-posted before returning so the outer loop still exits.
pub fn run_modal_dialog_loop(dialog_hwnd: HWND, done: &std::cell::Cell<bool>) {
    use windows::Win32::UI::WindowsAndMessaging::IsDialogMessageW;
    let mut msg = MSG::default();
    while !done.get() {
        // SAFETY: Standard Win32 modal dialog message pump.
        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if r.0 <= 0 {
            if r.0 == 0 {
                // Preserve outer WM_QUIT so the application exits cleanly after modal teardown.
                post_quit_message(msg.wParam.0 as i32);
            }
            break;
        }
        // SAFETY: Translates Tab/Enter/Esc/mnemonics for `dialog_hwnd`.
        if !unsafe { IsDialogMessageW(dialog_hwnd, &msg) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

/// The `WNDPROC` registered for `hwnd`'s window class: for a control subclassed with
/// `subclass_window`, the control's own procedure. Lets a subclass forward a message without
/// looking up its saved procedure in application state.
pub fn class_window_proc(hwnd: HWND) -> WNDPROC {
    use windows::Win32::UI::WindowsAndMessaging::{GCLP_WNDPROC, GetClassLongPtrW};
    // SAFETY: `hwnd` is a window handle; `GetClassLongPtrW` returns 0 on failure.
    let raw = unsafe { GetClassLongPtrW(hwnd, GCLP_WNDPROC) };
    if raw == 0 {
        return None;
    }
    // SAFETY: a non-zero `GCLP_WNDPROC` is the class's window procedure.
    Some(unsafe {
        std::mem::transmute::<usize, unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>(
            raw,
        )
    })
}

/// Forwards a message to a saved original `WNDPROC`.
///
/// # Safety
/// `prev` must be the original `WNDPROC` returned by `subclass_window` for `hwnd`.
pub unsafe fn call_window_proc(
    prev: WNDPROC,
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    // SAFETY: Caller guarantees `prev` matches `hwnd`.
    unsafe { CallWindowProcW(prev, hwnd, msg, wp, lp) }
}

pub fn set_window_bounds(hwnd: HWND, rc: RECT) {
    // SAFETY: `hwnd` is a valid window handle.
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            None,
            rc.left,
            rc.top,
            (rc.right - rc.left).max(0),
            (rc.bottom - rc.top).max(0),
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
}

/// Shows `hwnd` maximized.
pub fn show_window_maximized(hwnd: HWND) {
    // SAFETY: `hwnd` is a valid window handle.
    unsafe {
        let _ = ShowWindow(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWMAXIMIZED,
        );
    }
}

/// Checks a radio item inside the menu bar attached to `hwnd` (searches submenus by command ID).
pub fn check_window_menu_radio(hwnd: HWND, first_id: u32, last_id: u32, check_id: u32) {
    // SAFETY: `GetMenu` returns a non-owning reference to the window's menu bar.
    unsafe {
        let hmenu = GetMenu(hwnd);
        if !hmenu.is_invalid() {
            let _ = CheckMenuRadioItem(hmenu, first_id, last_id, check_id, MF_BYCOMMAND.0);
        }
    }
}

/// Reads the display text of a menu command ID attached to `hwnd` (test helper).
#[cfg(any(test, feature = "test-helpers"))]
pub fn menu_item_text_by_command(hwnd: HWND, cmd_id: u32) -> Option<String> {
    use windows::Win32::UI::WindowsAndMessaging::GetMenuStringW;
    // SAFETY: `GetMenu` returns a non-owning menu bar handle; `GetMenuStringW` writes into our
    // bounded UTF-16 buffer and returns the length in code units (or 0 if not found).
    unsafe {
        let hmenu = GetMenu(hwnd);
        if hmenu.is_invalid() {
            return None;
        }
        let mut buf = [0u16; 256];
        let len = GetMenuStringW(hmenu, cmd_id, Some(&mut buf), MF_BYCOMMAND);
        if len <= 0 {
            return None;
        }
        let n = (len as usize).min(buf.len());
        Some(String::from_utf16_lossy(&buf[..n]))
    }
}

/// Returns `true` if virtual key `vk` is currently pressed on the UI thread.
pub fn is_key_down(vk: u16) -> bool {
    // SAFETY: `GetKeyState` reads synchronous keyboard state on the current thread.
    unsafe { GetKeyState(vk as i32) < 0 }
}

/// Converts screen coordinates to client coordinates of `hwnd`.
pub fn screen_to_client(hwnd: HWND, mut pt: POINT) -> POINT {
    // SAFETY: `pt` is a valid mutable stack POINT.
    let _ = unsafe { windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt) };
    pt
}

/// Converts client coordinates of `hwnd` to screen coordinates.
pub fn client_to_screen(hwnd: HWND, mut pt: POINT) -> POINT {
    // SAFETY: `pt` is a valid mutable stack POINT.
    let _ = unsafe { windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pt) };
    pt
}

/// Returns the system `(dx, dy)` mouse-drag threshold (`SM_CXDRAG`, `SM_CYDRAG`).
pub fn drag_threshold() -> (i32, i32) {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXDRAG, SM_CYDRAG};
    // SAFETY: `GetSystemMetrics` has no preconditions.
    let dx = unsafe { GetSystemMetrics(SM_CXDRAG) }.max(4);
    let dy = unsafe { GetSystemMetrics(SM_CYDRAG) }.max(4);
    (dx, dy)
}

/// Enables or disables a window (used for modal child dialogs).
pub fn enable_window(hwnd: HWND, enable: bool) {
    // SAFETY: `EnableWindow` on a valid HWND has no memory-safety preconditions.
    let _ = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(hwnd, enable) };
}

/// Brings `hwnd` to the foreground.
pub fn set_foreground_window(hwnd: HWND) {
    // SAFETY: `SetForegroundWindow` has no memory-safety preconditions.
    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd) };
}

/// Returns the current foreground top-level window, if any.
pub fn get_foreground_window() -> Option<HWND> {
    // SAFETY: `GetForegroundWindow` takes no arguments and returns null if none.
    let h = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
    (!h.is_invalid()).then_some(h)
}

/// Shows a standard Yes/No confirmation `MessageBoxW` with No as the default button.
pub fn confirm_yes_no_default_no(owner: HWND, title: &WideCStr, body: &WideCStr) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_YESNO, MessageBoxW,
    };
    // SAFETY: Both strings are validated NUL-terminated UTF-16.
    let res = unsafe {
        MessageBoxW(
            Some(owner),
            body.as_pcwstr(),
            title.as_pcwstr(),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        )
    };
    res == IDYES
}

/// Shows a standard OK informational/warning `MessageBoxW`.
pub fn show_message_box(owner: HWND, title: &WideCStr, body: &WideCStr, warning: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{
        MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MessageBoxW,
    };
    let icon = if warning {
        MB_ICONWARNING
    } else {
        MB_ICONINFORMATION
    };
    // SAFETY: Both strings are validated NUL-terminated UTF-16.
    let _ = unsafe {
        MessageBoxW(
            Some(owner),
            body.as_pcwstr(),
            title.as_pcwstr(),
            MB_OK | icon,
        )
    };
}

/// Converts a client RECT of `hwnd` to screen coordinates.
pub fn client_rect_to_screen(hwnd: HWND, rc: RECT) -> RECT {
    let mut pts = [
        POINT {
            x: rc.left,
            y: rc.top,
        },
        POINT {
            x: rc.right,
            y: rc.bottom,
        },
    ];
    // SAFETY: `pts` is a valid stack array of two POINTs.
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pts[0]);
        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pts[1]);
    }
    RECT {
        left: pts[0].x,
        top: pts[0].y,
        right: pts[1].x,
        bottom: pts[1].y,
    }
}

/// Paints `hwnd` now if it has an invalid region (sends `WM_PAINT` synchronously).
pub fn update_window(hwnd: HWND) {
    // SAFETY: `UpdateWindow` on a window handle has no memory-safety preconditions.
    let _ = unsafe { windows::Win32::Graphics::Gdi::UpdateWindow(hwnd) };
}

/// Refresh rate (Hz) of the monitor showing `hwnd`, from the display settings, so it never
/// depends on how fast the app itself draws. VMs that report 0/1 ("hardware default") fall back
/// to DWM's composition rate. `None` if neither is known.
pub fn monitor_refresh_hz(hwnd: HWND) -> Option<f64> {
    use windows::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};
    use windows::Win32::Graphics::Gdi::{
        DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW,
        MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow,
    };
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `mi` / `dm` have their sizes set; `szDevice` is NUL-terminated by the OS.
    let hz = unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        (GetMonitorInfoW(mon, (&mut mi as *mut MONITORINFOEXW).cast::<MONITORINFO>()).as_bool()
            && EnumDisplaySettingsW(
                windows::core::PCWSTR(mi.szDevice.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut dm,
            )
            .as_bool())
        .then_some(dm.dmDisplayFrequency)
    };
    if let Some(hz) = hz.filter(|&hz| hz > 1) {
        return Some(f64::from(hz));
    }
    let mut t = DWM_TIMING_INFO {
        cbSize: size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `t.cbSize` is set; a null window asks for the composition timing.
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut t) }.ok()?;
    let r = t.rateRefresh;
    (r.uiNumerator != 0 && r.uiDenominator != 0)
        .then(|| f64::from(r.uiNumerator) / f64::from(r.uiDenominator))
}

pub fn dwm_flush() {
    // SAFETY: Standard compositor sync call.
    let _ = unsafe { DwmFlush() };
}

/// Extracts signed `(x, y)` coordinates from a mouse message `LPARAM`.
#[inline]
pub const fn lparam_point(lp: LPARAM) -> POINT {
    let raw = lp.0 as u32;
    POINT {
        x: (raw & 0xFFFF) as i16 as i32,
        y: ((raw >> 16) & 0xFFFF) as i16 as i32,
    }
}

/// Extracts signed wheel delta from `WM_MOUSEWHEEL` `WPARAM`.
#[inline]
pub const fn wparam_wheel_delta(wp: WPARAM) -> i16 {
    ((wp.0 >> 16) & 0xFFFF) as u16 as i16
}

/// Replaces a top-level window's menu bar atomically without leaking the previous `HMENU`.
///
/// The newly attached `Menu` is marked owned by the window; any detached previous `Menu` is
/// immediately destroyed via `Drop`.
pub fn replace_window_menu(
    hwnd: HWND,
    current: &mut Option<Menu>,
    mut next: Menu,
) -> Result<(), WinError> {
    // SAFETY: `hwnd` and `next.as_raw()` are valid handles.
    unsafe { SetMenu(hwnd, Some(next.as_raw())) }.map_err(|e| WinError::from_windows(&e))?;
    next.mark_owned_by_window();
    if let Some(mut old) = current.replace(next) {
        old.mark_detached_from_window();
        drop(old);
    }
    // SAFETY: `hwnd` is a valid top-level window.
    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::DrawMenuBar(hwnd) };
    Ok(())
}

/// Normal (restored) window bounds and maximize state queried from `GetWindowPlacement`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowPlacementInfo {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
}

/// Queries the normal (restored) screen rectangle and maximized state of `hwnd`.
pub fn get_window_placement_info(hwnd: HWND) -> Option<WindowPlacementInfo> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowPlacement, SW_SHOWMAXIMIZED, WINDOWPLACEMENT,
    };
    let mut wp = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: `hwnd` is a valid window and `wp.length` is initialized.
    unsafe { GetWindowPlacement(hwnd, &mut wp) }.ok()?;
    let rc = wp.rcNormalPosition;
    let width = rc.right - rc.left;
    let height = rc.bottom - rc.top;
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(WindowPlacementInfo {
        left: rc.left,
        top: rc.top,
        width,
        height,
        maximized: wp.showCmd == SW_SHOWMAXIMIZED.0 as u32,
    })
}

/// Clamps a saved window rectangle onto the nearest attached monitor's work area so a window saved
/// on a disconnected monitor never opens off-screen.
pub fn clamp_window_rect_to_monitor(
    left: i32,
    top: i32,
    width: i32,
    height: i32,
) -> (i32, i32, i32, i32) {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect,
    };
    let w = width.clamp(320, 8192);
    let h = height.clamp(240, 8192);
    let rc = RECT {
        left,
        top,
        right: left.saturating_add(w),
        bottom: top.saturating_add(h),
    };
    // SAFETY: `rc` is a valid stack `RECT`.
    let hmon = unsafe { MonitorFromRect(&rc, MONITOR_DEFAULTTONEAREST) };
    if hmon.is_invalid() {
        return (left, top, w, h);
    }
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `hmon` is valid and `mi.cbSize` is initialized.
    if !unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        return (left, top, w, h);
    }
    let work = mi.rcWork;
    let work_w = (work.right - work.left).max(320);
    let work_h = (work.bottom - work.top).max(240);
    let clamped_w = w.min(work_w);
    let clamped_h = h.min(work_h);
    let max_left = (work.right - clamped_w).max(work.left);
    let max_top = (work.bottom - clamped_h).max(work.top);
    let clamped_left = left.clamp(work.left, max_left);
    let clamped_top = top.clamp(work.top, max_top);
    (clamped_left, clamped_top, clamped_w, clamped_h)
}

/// Standard blocking Win32 message loop (`GetMessageW` sleeps with 0% CPU when idle).
pub fn run_message_loop() {
    let mut msg = MSG::default();
    // SAFETY: Standard Win32 message pump.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Creates the calling thread's message queue (so `post_thread_wake` can reach it) and returns
/// the thread id.
pub fn init_thread_message_queue() -> u32 {
    let mut msg = MSG::default();
    // SAFETY: `PeekMessageW` with `PM_NOREMOVE` only forces queue creation.
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::PeekMessageW(
            &mut msg,
            None,
            0,
            0,
            windows::Win32::UI::WindowsAndMessaging::PM_NOREMOVE,
        );
        windows::Win32::System::Threading::GetCurrentThreadId()
    }
}

/// Posts a `WM_NULL` to thread `tid` to wake its `wait_for_thread_messages`.
pub fn post_thread_wake(tid: u32) -> bool {
    // SAFETY: Posting `WM_NULL` to a thread queue has no side effects beyond waking it.
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
            tid,
            windows::Win32::UI::WindowsAndMessaging::WM_NULL,
            WPARAM(0),
            LPARAM(0),
        )
    }
    .is_ok()
}

/// Waits up to `timeout_ms` for any message on this thread's queue, then dispatches every
/// queued message (an STA thread must pump so COM and the shell can call back into it).
pub fn wait_and_pump_thread_messages(timeout_ms: u32) {
    use windows::Win32::UI::WindowsAndMessaging::{
        MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
    };
    // SAFETY: Waiting on no handles with a message wake mask is valid; the pump is standard.
    unsafe {
        let _ = MsgWaitForMultipleObjectsEx(None, timeout_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

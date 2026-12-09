//! Main window, 1-4 pane layout management, tabs, address bar, keyboard navigation,
//! change watching, slow-network handling, and Win32 message plumbing.
//!
//! All `unsafe` in `quad-explorer` is confined to Win32 window procedures and `WM_NOTIFY`
//! plumbing (`notify.rs`). `APP` (`RefCell<Option<App>>`, borrowed only through `AppAccess`) is NEVER held borrowed across any
//! Win32 call that can synchronously re-enter a window procedure (`SendMessageW`, `CreateWindowExW`,
//! `DestroyWindow`, `SetWindowPos`, `DeferWindowPos`, `ShowWindow`, `SetFocus`, `SetWindowTextW`,
//! `RedrawWindow`, `UpdateWindow`).

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use qx_core::config::MAX_FOLDER_SETS;
use qx_core::file_op_queue::{FileOpEvent, FileOpQueue, FileOpRequest};
use qx_core::file_ops::{FileOpOptions, FileOpPrompt, PromptReply, VerifiedIdentity};
use qx_core::{
    CancelToken, ClosedTabHistory, ColumnWidths, ConfigEvent, ConfigPaths, ConfigStartupRequest,
    ConfigStartupResult, ConfigWorker, DEFAULT_CONFIG_SHUTDOWN_TIMEOUT, FolderSet, FolderSetPane,
    IoPool, LayoutMode, LoadEvent, NavKey, PaneLayout, PaneTabs, Rect, SessionPane, SessionState,
    SessionTab, Settings, SettingsEdit, SortColumn, SplitterAxis, Tab, View, WatchEvent, Watcher,
    WidePath, WindowBounds, evict_excess_hidden_listings, is_valid_folder_set_name, move_selection,
};
use qx_win::user::{
    WindowSpec, adjust_window_rect_for_dpi, call_window_proc, check_window_menu_radio,
    clamp_window_rect_to_monitor, class_window_proc, client_to_screen, confirm_yes_no_default_no,
    defer_window_positions, drag_threshold, get_client_rect, get_dpi_for_window,
    get_vscroll_track_pos, get_window_placement_info, get_window_text_utf16, get_window_user_data,
    invalidate_rect, is_key_down, lparam_point, post_message, post_quit_message,
    register_window_class, release_capture, replace_window_menu, run_message_loop,
    screen_to_client, send_notify, set_capture, set_control_font, set_edit_selection, set_focus,
    set_window_bounds, subclass_window, wparam_wheel_delta,
};
use qx_win::{ComInit, Menu, OwnedWindow, PaintDc, SharedCursor, WideCString, WinError};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::UI::Controls::NMHDR;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F2, VK_F5, VK_F6, VK_HOME,
    VK_LEFT, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CW_USEDEFAULT, DefWindowProcW, ES_AUTOHSCROLL, HTCLIENT, SB_BOTTOM, SB_LINEDOWN,
    SB_LINEUP, SB_PAGEDOWN, SB_PAGEUP, SB_THUMBPOSITION, SB_THUMBTRACK, SB_TOP, WA_INACTIVE,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_APP, WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE,
    WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_GETOBJECT, WM_KEYDOWN,
    WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_NOTIFY, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS, WM_SIZE,
    WM_SYSKEYDOWN, WM_TIMER, WM_VSCROLL, WM_XBUTTONDOWN, WS_BORDER, WS_CHILD, WS_CLIPCHILDREN,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use crate::file_ops_ui::{
    BannerHit, FileOpBanner, banner_from_report, hit_test_banner, paint_banner,
    rename_stem_selection_end, show_conflict_dialog, show_new_folder_dialog,
    show_non_recyclable_dialog, show_readonly_dialog, show_save_folder_set_dialog,
    unique_new_folder_name,
};
use crate::icons::IconCache;
use crate::list_pane::{
    InlineRename, NavBarMetrics, PANE_CLASS_NAME, Pane, PaneHit, PaneUiSync, PendingWatchReconcile,
    SLOW_NET_TIMER_ID,
};
use crate::notify::{
    NmGoUp, NmPaneActivated, NmRowActivated, PaneNotifyAction, QXN_GO_UP, QXN_PANE_ACTIVATED,
    QXN_ROW_ACTIVATED, decode_pane_notify, handle_query_text,
};
use crate::theme::Theme;

const MAIN_CLASS_NAME: &str = "QxMainWindow";
const WM_APP_LOADED: u32 = WM_APP + 1;
const WM_APP_WATCH: u32 = WM_APP + 2;
const WM_APP_ICONS: u32 = WM_APP + 3;
/// Posted to a pane by UI Automation `Invoke` on a row (`wParam` = row): open it like Enter.
const WM_APP_UIA_INVOKE: u32 = WM_APP + 4;
/// `xtask perf` scripted step (`wParam` = `perf::Action` index); only with `QX_PERF_OUT` set.
const WM_APP_PERF: u32 = WM_APP + 5;
/// Posted by `FileOpQueue` whenever a progress update, interactive prompt, or completion arrives.
const WM_APP_FILEOP: u32 = WM_APP + 6;
/// An identity capture was refused because `MAX_PENDING_CAPTURES` were already in flight.
const WM_APP_CAPTURE_REFUSED: u32 = WM_APP + 7;
/// Self-driving soak step (posted only with `--features soak`, §4.6).
const WM_APP_SOAK: u32 = WM_APP + 8;
/// Posted by `ConfigWorker` whenever an off-UI-thread config load or save finishes.
const WM_APP_CONFIG: u32 = WM_APP + 9;
/// Posted to the main window once `APP` is released while work deferred by `handle_while_busy`
/// waits in `DEFERRED`.
const WM_APP_DRAIN: u32 = WM_APP + 10;
/// Marker in `Deferred::messages` for a `WM_PAINT` that got default handling: replayed as an
/// invalidation.
const DEFERRED_REPAINT: u32 = WM_APP + 11;

/// Messages that reached a window procedure while `APP` was borrowed, i.e. a Win32 call made
/// under the borrow sent or pumped messages. `handle_while_busy` defers or default-handles them
/// instead of aborting on a double borrow; UI tests assert this stays 0 so such call sites get
/// fixed.
static REENTRANT_APP_MESSAGES: AtomicUsize = AtomicUsize::new(0);

/// `APP`'s cell. Every borrow goes through `AppAccess`, which runs `after_app_release` when the
/// borrow ends, so work deferred while `APP` was borrowed is always picked up.
struct AppSlot(RefCell<Option<App>>);

trait AppAccess {
    fn with_borrow<R>(&'static self, f: impl FnOnce(&Option<App>) -> R) -> R;
    fn with_borrow_mut<R>(&'static self, f: impl FnOnce(&mut Option<App>) -> R) -> R;
    /// `None` instead of a panic when `APP` is already borrowed (or the thread is exiting).
    fn try_with_borrow_mut<R>(&'static self, f: impl FnOnce(&mut Option<App>) -> R) -> Option<R>;
}

impl AppAccess for std::thread::LocalKey<AppSlot> {
    fn with_borrow<R>(&'static self, f: impl FnOnce(&Option<App>) -> R) -> R {
        let out = self.with(|s| f(&s.0.borrow()));
        after_app_release();
        out
    }

    fn with_borrow_mut<R>(&'static self, f: impl FnOnce(&mut Option<App>) -> R) -> R {
        let out = self.with(|s| f(&mut s.0.borrow_mut()));
        after_app_release();
        out
    }

    fn try_with_borrow_mut<R>(&'static self, f: impl FnOnce(&mut Option<App>) -> R) -> Option<R> {
        let out = self
            .try_with(|s| s.0.try_borrow_mut().ok().map(|mut slot| f(&mut slot)))
            .ok()
            .flatten();
        after_app_release();
        out
    }
}

fn app_is_borrowed() -> bool {
    APP.try_with(|s| s.0.try_borrow_mut().is_err())
        .unwrap_or(true)
}

/// State notifications that arrived while `APP` was borrowed. Kept outside `APP` so recording
/// them never needs a borrow. Nothing here replays user input or old parameters: the drain
/// (`WM_APP_DRAIN`, one at a time) re-reads the current state for each of them.
#[derive(Default)]
struct Deferred {
    main_hwnd: Cell<isize>,
    close_requested: Cell<bool>,
    fileop_wake: Cell<bool>,
    config_wake: Cell<bool>,
    /// The main window got `WM_DESTROY` under a borrow (never expected; debug builds assert).
    destroyed: Cell<bool>,
    /// A `WM_APP_DRAIN` is posted or still running: never more than one.
    drain_posted: Cell<bool>,
    draining: Cell<bool>,
    focus_changed: Cell<bool>,
    activated: Cell<bool>,
    dpi_changed: Cell<bool>,
    /// A button-up or capture change was dropped: a splitter, column-divider or file drag (or
    /// an EDIT's mouse selection) may still think the button is down.
    cancel_gesture: Cell<bool>,
    /// The window that took capture for the current gesture (0: none): only it is released.
    gesture_capture: Cell<isize>,
    /// The id of the gesture that `gesture_capture` belongs to.
    gesture_capture_id: Cell<u64>,
    /// The newest gesture, from before it takes capture until it ends or is cancelled (0: none).
    gesture_live: Cell<u64>,
    gesture_next_id: Cell<u64>,
    /// `(hwnd, msg, wParam)`: `DEFERRED_REPAINT` and `WM_SIZE` (re-read from the window),
    /// `WM_VSCROLL` (scrollbar re-synced to the view), `WM_APP_UIA_INVOKE` (its reservation is
    /// discarded), or one of our own posted `WM_APP_*` notifications (posted again).
    pending: RefCell<Vec<(isize, u32, usize)>>,
}

impl Deferred {
    fn has_work(&self) -> bool {
        self.close_requested.get()
            || self.fileop_wake.get()
            || self.config_wake.get()
            || self.destroyed.get()
            || self.focus_changed.get()
            || self.activated.get()
            || self.dpi_changed.get()
            || self.cancel_gesture.get()
            || !self.pending.borrow().is_empty()
    }

    fn reset(&self, main_hwnd: isize) {
        self.main_hwnd.set(main_hwnd);
        for flag in [
            &self.close_requested,
            &self.fileop_wake,
            &self.config_wake,
            &self.destroyed,
            &self.drain_posted,
            &self.draining,
            &self.focus_changed,
            &self.activated,
            &self.dpi_changed,
            &self.cancel_gesture,
        ] {
            flag.set(false);
        }
        self.pending.borrow_mut().clear();
        self.gesture_capture.set(0);
        self.gesture_capture_id.set(0);
        self.gesture_live.set(0);
    }

    fn note(&self, hwnd: HWND, msg: u32, wp: usize) {
        let entry = (hwnd.0 as isize, msg, wp);
        let mut v = self.pending.borrow_mut();
        if !v.contains(&entry) {
            v.push(entry);
        }
    }
}

thread_local! {
    static APP: AppSlot = const { AppSlot(RefCell::new(None)) };
    static DEFERRED: Deferred = Deferred::default();
}

fn is_live_window(hwnd: HWND) -> bool {
    // SAFETY: `IsWindow` accepts any handle value.
    unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(hwnd)) }.as_bool()
}

/// Runs after every `APP` borrow. Once the outermost one has ended: a teardown that cannot wait
/// for a drain (the main window is already gone) completes now, even if a drain was posted to it;
/// otherwise, when work was deferred and no drain is posted or running, posts one `WM_APP_DRAIN`.
fn after_app_release() {
    take_pending_gesture_cancel();
    let _ = DEFERRED.try_with(|d| {
        if !d.has_work() || app_is_borrowed() {
            return;
        }
        let main = HWND(d.main_hwnd.get() as *mut core::ffi::c_void);
        let alive = !main.is_invalid() && is_live_window(main);
        if d.destroyed.replace(false) || (d.close_requested.get() && !alive) {
            d.close_requested.set(false);
            finish_main_window(main);
            return;
        }
        if d.drain_posted.get() || !alive {
            return;
        }
        if post_message(main, WM_APP_DRAIN, WPARAM(0), LPARAM(0)) {
            d.drain_posted.set(true);
        }
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WndKind {
    Main,
    Pane,
    /// A subclassed `EDIT` (address bar or inline rename).
    Edit,
}

/// Handles `msg` without touching `APP` when `APP` is borrowed (a Win32 call made under the
/// borrow sent or pumped messages); `None` when `APP` is free.
///
/// - User input and commands (keyboard, mouse, scrolling, `WM_COMMAND`, context menus, UIA
///   invokes) are dropped: replayed later they could run out of order, change meaning or hit
///   another pane or folder set. The user repeats them. What only their handler would have
///   undone is noted: a button-up (cancel the gesture), a scroll (re-sync the scrollbar), an
///   invoke (discard its reservation).
/// - Close, file-op and config wake-ups, repaints, size, DPI, focus, activation and capture
///   changes (a capture change cancels the gesture), and our own `WM_APP_*` notifications are
///   noted; the drain re-reads current state.
/// - Everything else gets immediate native handling.
fn handle_while_busy(
    kind: WndKind,
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> Option<LRESULT> {
    use windows::Win32::UI::WindowsAndMessaging as w;
    let native = || {
        if kind == WndKind::Edit {
            // SAFETY: the class procedure is the EDIT control's own `WNDPROC`.
            unsafe { call_window_proc(class_window_proc(hwnd), hwnd, msg, wp, lp) }
        } else {
            // SAFETY: native handling of a message we do not handle now.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    };
    match APP.try_with(|s| s.0.try_borrow_mut().is_err()) {
        Ok(false) => return None,
        Ok(true) => {}
        // Thread teardown: app state is gone, so there is nothing to defer for.
        Err(_) => return Some(native()),
    }
    if REENTRANT_APP_MESSAGES.fetch_add(1, Ordering::Relaxed) == 0 {
        qx_core::logging::warn_nonblocking(
            module_path!(),
            &format!("message {msg:#06x} re-entered the UI while app state was borrowed"),
        );
    }
    let main = kind == WndKind::Main;
    let user_input = (w::WM_KEYFIRST..=w::WM_KEYLAST).contains(&msg)
        || (w::WM_MOUSEFIRST..=w::WM_MOUSELAST).contains(&msg)
        || matches!(
            msg,
            w::WM_COMMAND | w::WM_CONTEXTMENU | w::WM_VSCROLL | WM_APP_UIA_INVOKE
        );
    if user_input {
        let _ = DEFERRED.try_with(|d| match msg {
            // Only the dropped handler would have ended the gesture or taken the reservation.
            w::WM_LBUTTONUP | w::WM_RBUTTONUP | w::WM_MBUTTONUP | w::WM_XBUTTONUP => {
                d.cancel_gesture.set(true)
            }
            w::WM_VSCROLL | WM_APP_UIA_INVOKE if kind == WndKind::Pane => d.note(hwnd, msg, 0),
            _ => {}
        });
        qx_core::logging::debug_nonblocking(
            module_path!(),
            &format!("dropped user input {msg:#06x} that arrived while app state was borrowed"),
        );
        return Some(LRESULT(0));
    }
    enum Then {
        Done,
        Native,
    }
    let then = DEFERRED
        .try_with(|d| match msg {
            w::WM_CLOSE if main => {
                d.close_requested.set(true);
                Then::Done
            }
            WM_APP_FILEOP if main => {
                d.fileop_wake.set(true);
                Then::Done
            }
            WM_APP_CONFIG if main => {
                d.config_wake.set(true);
                Then::Done
            }
            WM_APP_DRAIN if main => {
                // The posted drain was consumed here: post another once the borrow ends.
                d.drain_posted.set(false);
                Then::Done
            }
            WM_APP_LOADED
            | WM_APP_WATCH
            | WM_APP_ICONS
            | WM_APP_PERF
            | WM_APP_SOAK
            | WM_APP_CAPTURE_REFUSED => {
                d.note(hwnd, msg, wp.0);
                Then::Done
            }
            w::WM_DESTROY if main => {
                #[cfg(test)]
                let expected = tests::ALLOW_BUSY_DESTROY.get();
                #[cfg(not(test))]
                let expected = false;
                debug_assert!(expected, "main window destroyed while APP was borrowed");
                d.destroyed.set(true);
                Then::Done
            }
            w::WM_DESTROY if kind == WndKind::Pane => {
                qx_win::uia::release_window(hwnd);
                Then::Native
            }
            w::WM_PAINT => {
                // Native handling validates the region; the drain invalidates it again.
                d.note(hwnd, DEFERRED_REPAINT, 0);
                Then::Native
            }
            w::WM_SIZE if kind != WndKind::Edit => {
                d.note(hwnd, w::WM_SIZE, 0);
                Then::Native
            }
            w::WM_CAPTURECHANGED if kind != WndKind::Edit => {
                forget_gesture_capture(hwnd);
                d.cancel_gesture.set(true);
                Then::Native
            }
            w::WM_DPICHANGED if main => {
                d.dpi_changed.set(true);
                Then::Done
            }
            w::WM_ACTIVATE if main => {
                d.activated.set(true);
                Then::Native
            }
            w::WM_SETFOCUS | w::WM_KILLFOCUS => {
                d.focus_changed.set(true);
                Then::Native
            }
            _ => Then::Native,
        })
        .unwrap_or(Then::Native);
    Some(match then {
        Then::Done => LRESULT(0),
        Then::Native => native(),
    })
}

/// `WM_APP_DRAIN`: handles what arrived while `APP` was borrowed by re-reading current state:
/// file-op and config events, repaints, layout from current client sizes, capture, DPI,
/// activation and focus, our own notifications, then a requested close through the normal close
/// path. `drain_posted` stays set until it returns, so a modal prompt inside cannot start a
/// second drain; work deferred meanwhile gets a new drain afterwards.
fn run_deferred(main_hwnd: HWND) {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_SIZE, WM_VSCROLL};
    #[cfg(test)]
    tests::note_drain_enter();
    if DEFERRED
        .try_with(|d| d.draining.replace(true))
        .unwrap_or(true)
    {
        return; // a drain is already running further up this stack
    }
    let Ok((fileop, config, close, focus, activated, dpi, gesture, pending)) =
        DEFERRED.try_with(|d| {
            d.drain_posted.set(true);
            (
                d.fileop_wake.take(),
                d.config_wake.take(),
                d.close_requested.take(),
                d.focus_changed.take(),
                d.activated.take(),
                d.dpi_changed.take(),
                d.cancel_gesture.take(),
                d.pending.take(),
            )
        })
    else {
        return;
    };
    if gesture {
        cancel_gestures(main_hwnd);
    }
    if fileop {
        drain_file_op_events();
    }
    if config {
        drain_config_events();
    }
    for (raw, msg, wp) in pending {
        let hwnd = HWND(raw as *mut core::ffi::c_void);
        if !is_live_window(hwnd) {
            continue;
        }
        match msg {
            DEFERRED_REPAINT => invalidate_rect(hwnd, None),
            WM_SIZE => {
                let rc = get_client_rect(hwnd);
                let size = ((rc.bottom as u16 as isize) << 16) | rc.right as u16 as isize;
                // SAFETY: our own live window; the size is its current client size.
                unsafe { SendMessageW(hwnd, WM_SIZE, Some(WPARAM(0)), Some(LPARAM(size))) };
            }
            WM_VSCROLL => {
                // The thumb may sit where a dropped track left it: put it back on the view.
                let sync = APP.with_borrow(|slot| {
                    let app = slot.as_ref()?;
                    let pane = app.panes.iter().find(|p| p.hwnd() == hwnd)?;
                    Some(pane.scroll_sync(&app.theme))
                });
                if let Some(s) = sync {
                    s.apply();
                }
            }
            WM_APP_UIA_INVOKE => {
                // Only its handler takes the reservation, and a new Invoke is refused while it
                // is held, so this is the dropped request's item: discard it, unactivated.
                APP.with_borrow_mut(|slot| {
                    if let Some(p) = slot
                        .as_mut()
                        .and_then(|a| a.panes.iter_mut().find(|p| p.hwnd() == hwnd))
                    {
                        p.uia_invoke = None;
                    }
                });
            }
            msg => {
                post_message(hwnd, msg, WPARAM(wp), LPARAM(0));
            }
        }
    }
    if dpi && is_live_window(main_hwnd) {
        let dpi = get_dpi_for_window(main_hwnd) as usize;
        // SAFETY: our own live window; a null `lParam` means "no suggested rectangle".
        unsafe {
            SendMessageW(
                main_hwnd,
                WM_DPICHANGED,
                Some(WPARAM((dpi << 16) | dpi)),
                None,
            )
        };
    }
    // SAFETY: `GetActiveWindow` has no preconditions.
    if activated && unsafe { GetActiveWindow() } == main_hwnd {
        refresh_active_network_pane();
    }
    if focus {
        resync_focus(main_hwnd);
    }
    if close {
        close_main_window(main_hwnd);
    }
    let _ = DEFERRED.try_with(|d| {
        d.drain_posted.set(false);
        d.draining.set(false);
    });
    #[cfg(test)]
    tests::note_drain_exit();
    // Work deferred while this drain ran (e.g. during a modal prompt) gets the next drain.
    after_app_release();
}

/// After a button-up or capture change was dropped: ends any splitter, column-divider or file
/// drag without a further resize or a drop (state and highlights cleared first), then releases
/// capture only if the window that took it for the gesture (an EDIT's mouse selection included)
/// still holds it.
fn cancel_gestures(main_hwnd: HWND) {
    let splitter = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        app.dragging_col = None;
        app.dragging_splitter.take()
    });
    // A cancel ends every gesture, one still taking capture included.
    let _ = DEFERRED.try_with(|d| d.gesture_live.set(0));
    cancel_internal_drag();
    release_gesture_capture(None);
    if splitter.is_some() && is_live_window(main_hwnd) {
        invalidate_rect(main_hwnd, None);
    }
}

/// Consumes a gesture cancel recorded while `APP` was borrowed, once it is free: called as the
/// outermost borrow ends and first in every gesture handler, so no later mouse move or
/// button-up can resize, retarget or drop first. True if a cancel ran.
fn take_pending_gesture_cancel() -> bool {
    let (pending, main) = DEFERRED
        .try_with(|d| {
            let pending = d.cancel_gesture.get() && !app_is_borrowed();
            (
                pending && d.cancel_gesture.replace(false),
                d.main_hwnd.get(),
            )
        })
        .unwrap_or((false, 0));
    if pending {
        cancel_gestures(HWND(main as *mut core::ffi::c_void));
    }
    pending
}

/// An EDIT takes capture itself for a mouse selection: a button-down starts a gesture before
/// the class procedure runs (see `settle_gesture_capture`).
fn edit_gesture_start(msg: u32) -> Option<u64> {
    use windows::Win32::UI::WindowsAndMessaging::{WM_LBUTTONDBLCLK, WM_LBUTTONDOWN};
    matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK).then(start_gesture)
}

/// Takes mouse capture for gesture `id`; `hwnd` keeps it only if `id` is still live before and
/// after `SetCapture`.
fn begin_gesture_capture(hwnd: HWND, id: u64) {
    let live = id != 0
        && DEFERRED
            .try_with(|d| d.gesture_live.get() == id)
            .unwrap_or(false);
    if !live {
        return;
    }
    set_capture(hwnd);
    settle_gesture_capture(hwnd, id);
}

/// A new gesture generation, taken before the gesture takes capture.
fn start_gesture() -> u64 {
    DEFERRED
        .try_with(|d| {
            let id = d.gesture_next_id.get().wrapping_add(1).max(1);
            d.gesture_next_id.set(id);
            d.gesture_live.set(id);
            id
        })
        .unwrap_or(0)
}

/// After `hwnd` took capture for gesture `id`. Taking capture calls the previous owner's
/// window procedure, where an older gesture may end (ending only the older id) or this one may
/// end or be cancelled (a normal or dropped button-up). While `id` is still the live gesture,
/// `hwnd` is recorded as its owner; if `id` is no longer live (and no newer live gesture has
/// already settled capture on `hwnd`), the capture `hwnd` holds is given back.
fn settle_gesture_capture(hwnd: HWND, id: u64) {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetCapture;
    // SAFETY: `GetCapture` has no preconditions.
    if unsafe { GetCapture() } != hwnd {
        return;
    }
    let release = DEFERRED
        .try_with(|d| {
            let live = d.gesture_live.get();
            if id != 0 && live == id {
                d.gesture_capture.set(hwnd.0 as isize);
                d.gesture_capture_id.set(id);
                false
            } else {
                let owned_by_live = live != 0
                    && d.gesture_capture.get() == hwnd.0 as isize
                    && d.gesture_capture_id.get() == live;
                !owned_by_live
            }
        })
        .unwrap_or(true);
    if release {
        release_capture();
    }
}

/// `hwnd` is losing capture: its gesture no longer owns any, so nothing is released for it.
fn forget_gesture_capture(hwnd: HWND) {
    let _ = DEFERRED.try_with(|d| {
        if d.gesture_capture.get() == hwnd.0 as isize {
            d.gesture_capture.set(0);
            d.gesture_capture_id.set(0);
        }
    });
}

/// Ends gesture `id` (or any settled gesture when `None`, during a cancel): invalidates `id`
/// while it is still the live gesture (including while capture acquisition is still in progress,
/// so `settle_gesture_capture` gives capture back), and releases capture only while the window
/// that took it for that gesture still holds it — never another window's (a dialog or other
/// top-level window on this thread included).
fn release_gesture_capture(id: Option<u64>) {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetCapture;
    let owner = DEFERRED
        .try_with(|d| match id {
            Some(0) => 0,
            Some(id) => {
                if d.gesture_live.get() == id {
                    d.gesture_live.set(0);
                }
                if d.gesture_capture_id.get() == id {
                    d.gesture_capture_id.set(0);
                    d.gesture_capture.take()
                } else {
                    0
                }
            }
            None => {
                d.gesture_live.set(0);
                d.gesture_capture_id.set(0);
                d.gesture_capture.take()
            }
        })
        .unwrap_or(0);
    // SAFETY: `GetCapture` has no preconditions.
    if owner != 0 && unsafe { GetCapture() }.0 as isize == owner {
        release_capture();
    }
}

/// After focus moved while `APP` was borrowed: applies what the focus handlers would have, from
/// where focus is now.
fn resync_focus(main_hwnd: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_SETFOCUS};
    let focus = qx_win::user::get_focus();
    let (edit_pane, unfocused_renames) = APP.with_borrow(|slot| {
        let Some(app) = slot.as_ref() else {
            return (None, Vec::new());
        };
        let edit_pane = app.panes.iter().position(|p| Some(p.edit_hwnd()) == focus);
        let renames = app
            .panes
            .iter()
            .filter(|p| {
                p.rename_edit
                    .as_ref()
                    .is_some_and(|r| Some(r.edit.hwnd()) != focus)
            })
            .map(|p| p.id)
            .collect::<Vec<_>>();
        (edit_pane, renames)
    });
    // An inline rename that lost focus is cancelled, as its `WM_KILLFOCUS` would have done.
    for id in unfocused_renames {
        finish_inline_rename_for_pane_id(id, false, false);
    }
    if focus == Some(main_hwnd) {
        // SAFETY: our own window; the handler forwards focus to the active pane.
        unsafe { SendMessageW(main_hwnd, WM_SETFOCUS, None, None) };
    } else if let Some(i) = edit_pane {
        activate_pane(i, false);
    }
}

/// On activation: refreshes the active pane in the background if it shows a network folder.
fn refresh_active_network_pane() {
    let sync = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        let idx = app.active_pane;
        let pane = app.panes.get(idx)?;
        if pane.visible && pane.path().is_network() && !pane.loading && !pane.deferred_network {
            app.start_pane_background_refresh(idx)
        } else {
            None
        }
    });
    if let Some(s) = sync {
        s.apply();
    }
}

/// Ends a paint (`EndPaint`) — always with `APP` released.
fn end_paint(paint_dc: PaintDc) {
    #[cfg(test)]
    if let Some(hook) = tests::BEFORE_END_PAINT.get() {
        hook();
    }
    debug_assert!(!app_is_borrowed(), "EndPaint while APP was borrowed");
    drop(paint_dc);
}

/// The normal close path: `DefWindowProcW`'s `WM_CLOSE` handling destroys the window (`OwnedWindow`
/// skips a handle that is already gone), and `WM_DESTROY` saves the session and quits.
fn close_main_window(hwnd: HWND) {
    debug_assert!(
        !app_is_borrowed(),
        "main window closed while APP was borrowed"
    );
    // SAFETY: `hwnd` is our main window.
    unsafe { DefWindowProcW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) };
}

#[cfg(feature = "soak")]
static SOAK_FAILED: AtomicBool = AtomicBool::new(false);

/// Returns `true` if a `--features soak` run aborted due to a workload/verification error.
#[cfg(feature = "soak")]
pub fn soak_failed() -> bool {
    SOAK_FAILED.load(Ordering::Acquire)
}

const CMD_EXIT: usize = 1001;
const CMD_LAYOUT_1: usize = 2001;
const CMD_LAYOUT_2H: usize = 2002;
const CMD_LAYOUT_2V: usize = 2003;
const CMD_LAYOUT_3: usize = 2004;
const CMD_LAYOUT_4: usize = 2005;
const CMD_TAB_NEW: usize = 3001;
const CMD_TAB_CLOSE: usize = 3002;
const CMD_TAB_NEXT: usize = 3003;
const CMD_TAB_PREV: usize = 3004;
const CMD_TAB_REOPEN: usize = 3005;
const CMD_NAV_BACK: usize = 3010;
const CMD_NAV_FORWARD: usize = 3011;
const CMD_NAV_UP: usize = 3012;
const CMD_NAV_REFRESH: usize = 3013;
const CMD_FOCUS_ADDRESS: usize = 3014;
const CMD_NEXT_PANE: usize = 3015;
const CMD_PREV_PANE: usize = 3016;
const CMD_SORT_NAME: usize = 4001;
const CMD_SORT_SIZE: usize = 4002;
const CMD_SORT_MODIFIED: usize = 4003;
const CMD_SORT_TYPE: usize = 4004;
const CMD_FILE_COPY: usize = 5001;
const CMD_FILE_CUT: usize = 5002;
const CMD_FILE_PASTE: usize = 5003;
const CMD_FILE_COPY_OTHER_PANE: usize = 5004;
const CMD_FILE_MOVE_OTHER_PANE: usize = 5005;
const CMD_FILE_RENAME: usize = 5006;
const CMD_FILE_NEW_FOLDER: usize = 5007;
const CMD_FILE_DELETE_RECYCLE: usize = 5008;
const CMD_FILE_DELETE_PERM: usize = 5009;
const CMD_SELECT_ALL: usize = 5010;
const CMD_OPEN_ITEM: usize = 5011;
const CMD_WINDOWS_MENU: usize = 5012;
const CMD_FOLDER_SET_SAVE: usize = 6001;
const CMD_FOLDER_SET_LOAD_BASE: usize = 6100;
const CMD_FOLDER_SET_DELETE_BASE: usize = 6200;

/// Internal copy/cut selection stored in `App` (no OLE clipboard bloat).
#[derive(Debug, Clone)]
struct ClipboardItems {
    capture_id: u64,
    items: Vec<(WidePath, Vec<u16>)>,
    /// `None` while off-UI-thread identity capture is still in flight; `Some(ids)` once ready.
    expected_identities: Option<Vec<Option<VerifiedIdentity>>>,
    is_cut: bool,
}

/// Active non-OLE internal drag between panes (docs/architecture.md §3).
struct InternalDrag {
    gesture_id: u64,
    src_pane_idx: usize,
    src_pane_id: usize,
    src_path: WidePath,
    src_local_dir: Option<Vec<u16>>,
    items: Vec<Vec<u16>>,
    capture_id: Option<u64>,
    /// `None` until off-UI-thread identity capture completes.
    expected_identities: Option<Vec<Option<VerifiedIdentity>>>,
    clicked_row: usize,
    preserve_multi_until_up: bool,
    start_screen: POINT,
    active: bool,
    target_pane_idx: Option<usize>,
    target_folder_row: Option<usize>,
    target_dir: Option<WidePath>,
    is_copy: bool,
}

/// Where an off-UI-thread `JobKind::CaptureSelection` result is stored besides the issued
/// operations waiting on it (`IssuedOps`).
enum CaptureStore {
    /// Only issued operations use it (or its owner went away).
    None,
    Clipboard,
    InlineRename {
        pane_id: usize,
    },
    InternalDrag,
}

/// A capture in flight. It stays here until `IoPool` answers its request ID (it answers every
/// request, also when cancelled or dropped), so the count below is the real backlog.
struct PendingCaptureEntry {
    request_id: u64,
    cancel: CancelToken,
    store: CaptureStore,
}

/// Captures beyond this are refused with a banner instead of piling up behind a slow share.
const MAX_PENDING_CAPTURES: usize = 32;

/// A file operation the user issued, waiting for its turn to enter the `FileOpQueue`.
enum IssuedAction {
    Submit {
        request: FileOpRequest,
        require_identities: bool,
    },
    ConfirmPermanentDelete {
        items: Vec<(WidePath, Vec<u16>)>,
    },
}

enum Need {
    Ready(Vec<Option<VerifiedIdentity>>),
    Capture(u64),
}

/// Operations in the order the user issued them. Only the head is ever dispatched, so a slow
/// identity capture can never let a later command overtake an earlier one.
#[derive(Default)]
struct IssuedOps {
    ops: std::collections::VecDeque<(IssuedAction, Need)>,
}

impl IssuedOps {
    fn push(&mut self, action: IssuedAction, need: Need) {
        self.ops.push_back((action, need));
    }

    fn waits_on(&self, request_id: u64) -> bool {
        self.ops
            .iter()
            .any(|(_, n)| matches!(n, Need::Capture(id) if *id == request_id))
    }

    fn fill(&mut self, request_id: u64, identities: &[Option<VerifiedIdentity>]) {
        for (_, need) in &mut self.ops {
            if matches!(need, Need::Capture(id) if *id == request_id) {
                *need = Need::Ready(identities.to_vec());
            }
        }
    }

    fn pop_ready(&mut self) -> Option<(IssuedAction, Vec<Option<VerifiedIdentity>>)> {
        if !matches!(self.ops.front(), Some((_, Need::Ready(_)))) {
            return None;
        }
        match self.ops.pop_front()? {
            (action, Need::Ready(ids)) => Some((action, ids)),
            (_, Need::Capture(_)) => None,
        }
    }
}

/// Startup configuration parsed from command-line arguments and persisted settings.
pub struct StartupConfig {
    pub layout: LayoutMode,
    pub paths: Vec<WidePath>,
    pub cli_override: bool,
    /// When `true` and `config_paths` is `None`, `ConfigWorker` resolves default/portable paths
    /// off the startup thread. Tests default to `false` so they never touch real `%APPDATA%`.
    pub resolve_default_config: bool,
    pub config_paths: Option<ConfigPaths>,
    pub config_shutdown_timeout: Duration,
    pub slow_net_ms: u32,
    #[cfg(feature = "soak")]
    pub soak: Option<crate::soak::SoakConfig>,
    #[cfg(any(test, feature = "test-hooks"))]
    pub io_hooks: qx_core::io_pool::IoTestHooks,
    #[cfg(any(test, feature = "test-hooks"))]
    pub config_hooks: qx_core::config_worker::ConfigTestHooks,
    #[cfg(test)]
    pub perf_override: Option<crate::perf::Probe>,
}

impl Default for StartupConfig {
    fn default() -> Self {
        Self {
            layout: LayoutMode::Four,
            paths: Vec::new(),
            cli_override: true,
            resolve_default_config: false,
            config_paths: None,
            config_shutdown_timeout: DEFAULT_CONFIG_SHUTDOWN_TIMEOUT,
            slow_net_ms: crate::list_pane::DEFAULT_SLOW_NET_MS,
            #[cfg(feature = "soak")]
            soak: None,
            #[cfg(any(test, feature = "test-hooks"))]
            io_hooks: qx_core::io_pool::IoTestHooks::default(),
            #[cfg(any(test, feature = "test-hooks"))]
            config_hooks: qx_core::config_worker::ConfigTestHooks::default(),
            #[cfg(test)]
            perf_override: None,
        }
    }
}

/// Application state owned on the UI thread.
///
/// Field order enforces safe deterministic drop:
/// 1. `panes` drop first (kills timers, sends `WatchCmd::Close`, destroys child `EDIT` and `Pane`
///    windows while `theme` fonts are still alive).
/// 2. `theme` drops (releases all GDI fonts/brushes/pens).
/// 3. `watcher` drops (drains final IOCP completion packets, closes port, joins thread).
/// 4. `io_pool` drops (cancels remaining work, bounded shutdown).
struct App {
    panes: Vec<Pane>,
    menu_bar: Option<Menu>,
    icons: IconCache,
    perf: Option<crate::perf::Probe>,
    #[cfg(feature = "soak")]
    soak: Option<crate::soak::SoakRunner>,
    config_worker: Option<ConfigWorker>,
    config_paths: Option<ConfigPaths>,
    resolve_default_config: bool,
    config_pending: bool,
    settings_loaded: bool,
    /// Exact `session.toml` text (every persisted field, incl. window placement and active pane)
    /// at the baseline: the applied session if one was restored, otherwise the startup placeholder.
    /// Shutdown writes only when the current text differs (or the file was proven absent).
    session_baseline: Option<String>,
    /// `false` only when the startup read proved no `session.toml` exists, so there is nothing to
    /// protect and a first-run close may create it. Unknown (restore disabled, spawn failure) = `true`.
    saved_session_exists: bool,
    settings_save_in_flight: bool,
    cli_override: bool,
    /// Set on any user input so a late asynchronous startup restore does not clobber active work.
    user_interacted: bool,
    show_window: bool,
    settings: Settings,
    settings_write_protected: bool,
    session_write_protected: bool,
    save_session_on_exit: bool,
    deferred_session_panes: Vec<Option<SessionPane>>,
    visible_panes: usize,
    closed_tabs: ClosedTabHistory,
    next_tab_id: u64,
    tab_use_seq: u64,
    slow_net_ms: u32,
    main_hwnd: HWND,
    alive: Arc<AtomicBool>,
    theme: Theme,
    layout: PaneLayout,
    saved_paths: Vec<WidePath>,
    active_pane: usize,
    next_pane_id: usize,
    watcher: Watcher,
    io_pool: IoPool,
    file_ops: FileOpQueue,
    file_op_completions: u64,
    last_file_op_ok: bool,
    last_file_op_summary: String,
    file_op_banner: FileOpBanner,
    clipboard: Option<ClipboardItems>,
    drag: Option<InternalDrag>,
    next_capture_id: u64,
    pending_captures: Vec<PendingCaptureEntry>,
    issued: IssuedOps,
    /// Set while the permanent-delete confirmation for the head operation is open, so a nested
    /// message loop never dispatches later operations ahead of it.
    confirm_open: bool,
    dragging_splitter: Option<(SplitterAxis, u64)>,
    hover_splitter: Option<SplitterAxis>,
    dragging_col: Option<(usize, SortColumn, u64)>,
    client_w: i32,
    client_h: i32,
    cursor_we: SharedCursor,
    cursor_ns: SharedCursor,
    cursor_all: SharedCursor,
}

impl App {
    /// Height available for the pane grid above the optional bottom file-op progress strip.
    #[inline]
    fn pane_area_height(&self) -> i32 {
        (self.client_h - self.file_op_banner.height(&self.theme)).max(0)
    }

    fn next_tab(&mut self, path: WidePath) -> Tab {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tab_use_seq += 1;
        Tab::new(id, path, self.tab_use_seq)
    }

    fn bump_use_seq(&mut self) -> u64 {
        self.tab_use_seq += 1;
        self.tab_use_seq
    }

    /// Submits an off-UI-thread selection identity capture on `IoPool` and records its follow-up
    /// action so no filesystem open or metadata query ever runs on the UI thread.
    /// Returns `None` (and shows a banner) when `MAX_PENDING_CAPTURES` are already in flight.
    fn enqueue_identity_capture(
        &mut self,
        pane_id: usize,
        parent: WidePath,
        local_dir: Option<Vec<u16>>,
        names: Vec<Vec<u16>>,
        store: CaptureStore,
    ) -> Option<u64> {
        if self.pending_captures.len() >= MAX_PENDING_CAPTURES {
            post_message(self.main_hwnd, WM_APP_CAPTURE_REFUSED, WPARAM(0), LPARAM(0));
            return None;
        }
        let request_id = self.next_capture_id;
        self.next_capture_id = self.next_capture_id.saturating_add(1);
        let cancel = self
            .io_pool
            .submit_identity_capture(pane_id, request_id, parent, local_dir, names);
        self.pending_captures.push(PendingCaptureEntry {
            request_id,
            cancel,
            store,
        });
        Some(request_id)
    }

    /// Detaches the capture from its owner. It is cancelled unless an issued operation still
    /// waits on it; the entry itself is released when `IoPool` answers the request ID.
    fn cancel_pending_capture(&mut self, request_id: u64) {
        let waited_on = self.issued.waits_on(request_id);
        if let Some(e) = self
            .pending_captures
            .iter_mut()
            .find(|e| e.request_id == request_id)
        {
            e.store = CaptureStore::None;
            if !waited_on {
                e.cancel.cancel();
            }
        }
    }

    /// Queues `action` behind every earlier issued operation. A capture that is no longer in
    /// flight can never answer, so it degrades to "no identities" (items skipped and reported).
    fn issue(&mut self, action: IssuedAction, need: Need) {
        let need = match need {
            Need::Capture(id) if !self.pending_captures.iter().any(|e| e.request_id == id) => {
                Need::Ready(Vec::new())
            }
            n => n,
        };
        self.issued.push(action, need);
    }

    fn evict_hidden_tabs(&mut self) {
        let visible = self.visible_panes;
        let max_hidden = self.settings.max_cached_hidden_tabs;
        let mut refs: Vec<&mut PaneTabs> = self.panes.iter_mut().map(|p| &mut p.tabs).collect();
        let _ = evict_excess_hidden_listings(&mut refs, visible, max_hidden);
    }

    /// Starts a foreground load (arming the watch on `IoPool` BEFORE baseline enumeration) +
    /// optional slow-network timer on `pane_index`.
    fn start_pane_navigate(
        &mut self,
        pane_index: usize,
        path: WidePath,
        record_history: bool,
    ) -> Option<PaneUiSync> {
        let slow_ms = self.slow_net_ms;
        let is_vis = pane_index < self.visible_panes;
        let watch_reg = if is_vis && !path.is_network() {
            Some(self.watcher.registrar())
        } else {
            None
        };
        if pane_index == 0
            && let Some(p) = self.perf.as_mut()
        {
            p.on_nav_start();
        }
        let pane = self.panes.get_mut(pane_index)?;
        let gen_id = pane.begin_navigate(path.clone(), record_history);
        pane.arm_slow_timer(&path, slow_ms);
        pane.cancel =
            Some(
                self.io_pool
                    .submit_with_watch(pane.id, gen_id, path.clone(), watch_reg),
            );
        if pane_index < self.saved_paths.len() {
            self.saved_paths[pane_index] = path;
        }
        let sync = PaneUiSync {
            scroll: Some(pane.scroll_sync(&self.theme)),
            address_rect: None,
            address_text: pane.address_text_sync(),
            invalidate: Some(pane.hwnd()),
        };
        Some(sync)
    }

    /// Starts a non-flickering background refresh (arming a fresh watch BEFORE baseline enumeration)
    /// on `pane_index`'s active tab.
    fn start_pane_background_refresh(&mut self, pane_index: usize) -> Option<PaneUiSync> {
        let slow_ms = self.slow_net_ms;
        let is_vis = pane_index < self.visible_panes;
        let pane = self.panes.get_mut(pane_index)?;
        let path = pane.path().clone();
        let watch_reg = if is_vis && !path.is_network() {
            Some(self.watcher.registrar())
        } else {
            None
        };
        let gen_id = pane.begin_background_refresh();
        pane.arm_slow_timer(&path, slow_ms);
        pane.cancel = Some(
            self.io_pool
                .submit_with_watch(pane.id, gen_id, path, watch_reg),
        );
        Some(PaneUiSync {
            scroll: Some(pane.scroll_sync(&self.theme)),
            address_rect: None,
            address_text: pane.address_text_sync(),
            invalidate: Some(pane.hwnd()),
        })
    }

    fn session_toml(&self) -> Option<String> {
        snapshot_session(self, self.main_hwnd).to_toml_string().ok()
    }

    fn session_snapshot_changed(&self) -> bool {
        self.session_baseline
            .as_ref()
            .is_some_and(|base| self.session_toml().as_ref() != Some(base))
    }
}

fn set_focus_if_foreground(main_hwnd: HWND, target: HWND) {
    if qx_win::user::get_foreground_window() == Some(main_hwnd) {
        set_focus(target);
    }
}

fn to_win_rect(r: Rect) -> RECT {
    RECT {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn to_wide_cstr(s: &str) -> Result<WideCString, WinError> {
    WideCString::new(s)
}

fn layout_to_cmd(mode: LayoutMode) -> u32 {
    match mode {
        LayoutMode::Single => CMD_LAYOUT_1 as u32,
        LayoutMode::TwoSideBySide => CMD_LAYOUT_2H as u32,
        LayoutMode::TwoStacked => CMD_LAYOUT_2V as u32,
        LayoutMode::Three => CMD_LAYOUT_3 as u32,
        LayoutMode::Four => CMD_LAYOUT_4 as u32,
    }
}

fn escape_menu_text(s: &str) -> String {
    s.replace('&', "&&")
}

fn build_menu_bar(initial_mode: LayoutMode, folder_sets: &[FolderSet]) -> Result<Menu, WinError> {
    let mut bar = Menu::new_bar()?;

    let mut file_menu = Menu::new_popup()?;
    file_menu.append_string(
        CMD_FILE_NEW_FOLDER,
        &to_wide_cstr("New &Folder\tCtrl+Shift+N")?,
    )?;
    file_menu.append_string(CMD_TAB_NEW, &to_wide_cstr("New &Tab\tCtrl+T")?)?;
    file_menu.append_string(CMD_TAB_CLOSE, &to_wide_cstr("&Close Tab\tCtrl+W")?)?;
    file_menu.append_separator()?;
    file_menu.append_string(CMD_FILE_COPY, &to_wide_cstr("&Copy\tCtrl+C")?)?;
    file_menu.append_string(CMD_FILE_CUT, &to_wide_cstr("Cu&t\tCtrl+X")?)?;
    file_menu.append_string(CMD_FILE_PASTE, &to_wide_cstr("&Paste\tCtrl+V")?)?;
    file_menu.append_string(
        CMD_FILE_COPY_OTHER_PANE,
        &to_wide_cstr("Copy to Other Pane\tShift+F5")?,
    )?;
    file_menu.append_string(
        CMD_FILE_MOVE_OTHER_PANE,
        &to_wide_cstr("Move to Other Pane\tShift+F6")?,
    )?;
    file_menu.append_separator()?;
    file_menu.append_string(CMD_FILE_RENAME, &to_wide_cstr("&Rename\tF2")?)?;
    file_menu.append_string(CMD_FILE_DELETE_RECYCLE, &to_wide_cstr("&Delete\tDel")?)?;
    file_menu.append_string(
        CMD_FILE_DELETE_PERM,
        &to_wide_cstr("Delete &Permanently\tShift+Del")?,
    )?;
    file_menu.append_separator()?;
    file_menu.append_string(CMD_EXIT, &to_wide_cstr("E&xit\tAlt+F4")?)?;
    bar.append_popup(file_menu, &to_wide_cstr("&File")?)?;

    let mut nav_menu = Menu::new_popup()?;
    nav_menu.append_string(CMD_NAV_BACK, &to_wide_cstr("&Back\tAlt+Left")?)?;
    nav_menu.append_string(CMD_NAV_FORWARD, &to_wide_cstr("&Forward\tAlt+Right")?)?;
    nav_menu.append_string(CMD_NAV_UP, &to_wide_cstr("&Up\tBackspace")?)?;
    nav_menu.append_separator()?;
    nav_menu.append_string(CMD_FOCUS_ADDRESS, &to_wide_cstr("&Address Bar\tAlt+D")?)?;
    nav_menu.append_string(CMD_NAV_REFRESH, &to_wide_cstr("&Refresh\tF5")?)?;
    bar.append_popup(nav_menu, &to_wide_cstr("&Navigate")?)?;

    let mut layout_menu = Menu::new_popup()?;
    layout_menu.append_string(CMD_LAYOUT_1, &to_wide_cstr("&1 Pane\tCtrl+1")?)?;
    layout_menu.append_string(
        CMD_LAYOUT_2H,
        &to_wide_cstr("&2 Panes (Side by Side)\tCtrl+2")?,
    )?;
    layout_menu.append_string(
        CMD_LAYOUT_2V,
        &to_wide_cstr("2 Panes (&Stacked)\tCtrl+Shift+2")?,
    )?;
    layout_menu.append_string(CMD_LAYOUT_3, &to_wide_cstr("&3 Panes\tCtrl+3")?)?;
    layout_menu.append_string(CMD_LAYOUT_4, &to_wide_cstr("&4 Panes (Quad)\tCtrl+4")?)?;
    layout_menu.check_radio_item(
        CMD_LAYOUT_1 as u32,
        CMD_LAYOUT_4 as u32,
        layout_to_cmd(initial_mode),
    );
    bar.append_popup(layout_menu, &to_wide_cstr("&Layout")?)?;

    let mut sets_menu = Menu::new_popup()?;
    sets_menu.append_string(
        CMD_FOLDER_SET_SAVE,
        &to_wide_cstr("&Save Current Folder Set...")?,
    )?;
    let valid_sets: Vec<(usize, String)> = folder_sets
        .iter()
        .take(MAX_FOLDER_SETS)
        .enumerate()
        .filter_map(|(i, fs_item)| {
            if !is_valid_folder_set_name(&fs_item.name) {
                log::warn!("skipping invalid folder set name at index {i} when building menu");
                return None;
            }
            Some((i, escape_menu_text(&fs_item.name)))
        })
        .collect();
    if !valid_sets.is_empty() {
        sets_menu.append_separator()?;
        for (i, label) in &valid_sets {
            if let Ok(wide) = to_wide_cstr(label) {
                let _ = sets_menu.append_string(CMD_FOLDER_SET_LOAD_BASE + *i, &wide);
            }
        }
        sets_menu.append_separator()?;
        let mut del_menu = Menu::new_popup()?;
        for (i, label) in &valid_sets {
            if let Ok(wide) = to_wide_cstr(label) {
                let _ = del_menu.append_string(CMD_FOLDER_SET_DELETE_BASE + *i, &wide);
            }
        }
        sets_menu.append_popup(del_menu, &to_wide_cstr("&Delete Folder Set")?)?;
    }
    bar.append_popup(sets_menu, &to_wide_cstr("Folder &Sets")?)?;

    // Same shortcut again flips the direction, like clicking the column header.
    let mut sort_menu = Menu::new_popup()?;
    sort_menu.append_string(CMD_SORT_NAME, &to_wide_cstr("by &Name	Ctrl+F3")?)?;
    sort_menu.append_string(CMD_SORT_TYPE, &to_wide_cstr("by &Type	Ctrl+F4")?)?;
    sort_menu.append_string(CMD_SORT_MODIFIED, &to_wide_cstr("by &Modified	Ctrl+F5")?)?;
    sort_menu.append_string(CMD_SORT_SIZE, &to_wide_cstr("by &Size	Ctrl+F6")?)?;
    bar.append_popup(sort_menu, &to_wide_cstr("&Sort")?)?;

    Ok(bar)
}

fn register_classes() -> Result<(), WinError> {
    let arrow = SharedCursor::arrow()?;
    register_window_class(
        &to_wide_cstr(MAIN_CLASS_NAME)?,
        Some(main_wndproc),
        CS_DBLCLKS,
        arrow,
    )?;
    register_window_class(
        &to_wide_cstr(PANE_CLASS_NAME)?,
        Some(list_pane_wndproc),
        CS_DBLCLKS,
        arrow,
    )?;
    Ok(())
}

/// Creates the main window, initializes `APP` state, panes, watcher, and I/O pool.
fn create_main_window(config: StartupConfig, show: bool) -> Result<OwnedWindow, WinError> {
    #[cfg(feature = "soak")]
    let is_soak = config.soak.is_some();
    #[cfg(not(feature = "soak"))]
    let is_soak = false;

    let alive = Arc::new(AtomicBool::new(true));
    let config_hwnd_slot = Arc::new(AtomicUsize::new(0));
    let wake_cfg_alive = Arc::clone(&alive);
    let wake_cfg_hwnd = Arc::clone(&config_hwnd_slot);
    let cfg_wake = move || {
        if wake_cfg_alive.load(Ordering::Acquire) {
            let raw = wake_cfg_hwnd.load(Ordering::Acquire);
            if raw != 0 {
                post_message(
                    HWND(raw as *mut core::ffi::c_void),
                    WM_APP_CONFIG,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    };
    #[cfg(any(test, feature = "test-hooks"))]
    let mut config_worker = ConfigWorker::with_hooks(
        cfg_wake,
        config.config_shutdown_timeout,
        config.config_hooks,
    );
    #[cfg(not(any(test, feature = "test-hooks")))]
    let mut config_worker =
        ConfigWorker::with_shutdown_timeout(cfg_wake, config.config_shutdown_timeout);

    // Kick off off-thread config resolution and reading BEFORE window/GDI/pool setup so local
    // profiles are usually ready without ever touching the filesystem on the startup/UI thread.
    let persistence_enabled = config.config_paths.is_some() || config.resolve_default_config;
    let mut config_pending = false;
    let mut fallback_paths_on_spawn_fail: Option<ConfigPaths> = None;
    if persistence_enabled {
        match config_worker.submit_startup_load(ConfigStartupRequest {
            override_paths: config.config_paths.clone(),
            load_session: !config.cli_override && !is_soak,
        }) {
            Ok(()) => {
                config_pending = true;
            }
            Err(_) => {
                // Worker thread could not spawn: clear `config_pending`, stay on defaults, and
                // retain explicit paths (or `resolve_default_config`) so later retries & exit save
                // still work if thread creation recovers.
                fallback_paths_on_spawn_fail = config.config_paths.clone();
            }
        }
    }

    register_classes()?;

    struct StartupResolved {
        config_paths: Option<ConfigPaths>,
        settings: Settings,
        settings_write_protected: bool,
        session_write_protected: bool,
        restored_session: Option<SessionState>,
        saved_session_exists: bool,
        config_pending: bool,
        settings_loaded: bool,
    }
    impl StartupResolved {
        fn apply(&mut self, res: Box<ConfigStartupResult>, cli_override: bool, is_soak: bool) {
            self.config_paths = Some(res.paths);
            self.settings = res.settings.value;
            self.settings_write_protected = res.settings.write_protected;
            self.settings_loaded = true;
            if let Some(sess_out) = res.session {
                self.session_write_protected = sess_out.write_protected;
                self.saved_session_exists = sess_out.existed;
                if !cli_override
                    && !is_soak
                    && self.settings.restore_session
                    && sess_out.existed
                    && !sess_out.value.panes.is_empty()
                {
                    self.restored_session = Some(sess_out.value);
                }
            }
            self.config_pending = false;
        }
    }

    let mut resolved = StartupResolved {
        config_paths: fallback_paths_on_spawn_fail,
        settings: Settings::default(),
        settings_write_protected: false,
        session_write_protected: false,
        restored_session: None,
        saved_session_exists: true,
        config_pending,
        settings_loaded: !persistence_enabled,
    };

    // Non-blocking poll: if local config already finished while classes registered, use it directly.
    if resolved.config_pending
        && let Some(ConfigEvent::StartupLoaded(res)) = config_worker.try_recv()
    {
        resolved.apply(res, config.cli_override, is_soak);
    }

    let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
    let ex_style = WINDOW_EX_STYLE::default();
    let (win_x, win_y, win_w, win_h, mut start_maximized) =
        if let Some(wb) = resolved.restored_session.as_ref().and_then(|s| s.window) {
            let (l, t, w, h) = clamp_window_rect_to_monitor(wb.left, wb.top, wb.width, wb.height);
            (l, t, w, h, wb.maximized)
        } else {
            let (w, h) = adjust_window_rect_for_dpi(1280, 800, style, true, ex_style, 96);
            (CW_USEDEFAULT, CW_USEDEFAULT, w, h, false)
        };

    let main_class = to_wide_cstr(MAIN_CLASS_NAME)?;
    let main_title = to_wide_cstr("quad-explorer")?;
    let main_window = OwnedWindow::create(&WindowSpec {
        ex_style,
        class_name: &main_class,
        title: &main_title,
        style,
        x: win_x,
        y: win_y,
        width: win_w,
        height: win_h,
        parent: None,
        child_id: None,
        create_param: None,
    })?;

    let main_hwnd = main_window.hwnd();
    let dpi = get_dpi_for_window(main_hwnd);
    let theme = Theme::for_dpi(dpi)?;
    let raw_hwnd = main_hwnd.0 as usize;

    let wake_io_alive = Arc::clone(&alive);
    let io_wake = move || {
        if wake_io_alive.load(Ordering::Acquire) {
            post_message(
                HWND(raw_hwnd as *mut core::ffi::c_void),
                WM_APP_LOADED,
                WPARAM(0),
                LPARAM(0),
            );
        }
    };
    #[cfg(any(test, feature = "test-hooks"))]
    let io_pool = IoPool::with_hooks(
        qx_core::io_pool::DEFAULT_IO_WORKERS,
        io_wake,
        config.io_hooks,
    )
    .map_err(|_| WinError(1))?;
    #[cfg(not(any(test, feature = "test-hooks")))]
    let io_pool =
        IoPool::new(qx_core::io_pool::DEFAULT_IO_WORKERS, io_wake).map_err(|_| WinError(1))?;

    let wake_icons_alive = Arc::clone(&alive);
    let icons = IconCache::new(Arc::new(move || {
        if wake_icons_alive.load(Ordering::Acquire) {
            post_message(
                HWND(raw_hwnd as *mut core::ffi::c_void),
                WM_APP_ICONS,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }));

    let wake_watch_alive = Arc::clone(&alive);
    let watcher = Watcher::new(move || {
        if wake_watch_alive.load(Ordering::Acquire) {
            post_message(
                HWND(raw_hwnd as *mut core::ffi::c_void),
                WM_APP_WATCH,
                WPARAM(0),
                LPARAM(0),
            );
        }
    })
    .map_err(|_| WinError(1))?;

    let wake_fileop_alive = Arc::clone(&alive);
    let file_ops = FileOpQueue::new(move || {
        if wake_fileop_alive.load(Ordering::Acquire) {
            post_message(
                HWND(raw_hwnd as *mut core::ffi::c_void),
                WM_APP_FILEOP,
                WPARAM(0),
                LPARAM(0),
            );
        }
    });

    // Second non-blocking poll right before building menu and panes: catches local reads that
    // completed while GDI/pools were initializing with zero blocking wait.
    if resolved.config_pending
        && let Some(ConfigEvent::StartupLoaded(res)) = config_worker.try_recv()
    {
        resolved.apply(res, config.cli_override, is_soak);
        if let Some(wb) = resolved.restored_session.as_ref().and_then(|s| s.window) {
            let (l, t, w, h) = clamp_window_rect_to_monitor(wb.left, wb.top, wb.width, wb.height);
            set_window_bounds(
                main_hwnd,
                RECT {
                    left: l,
                    top: t,
                    right: l + w,
                    bottom: t + h,
                },
            );
            start_maximized = wb.maximized;
        }
    }

    let StartupResolved {
        config_paths,
        settings,
        settings_write_protected,
        session_write_protected,
        restored_session,
        saved_session_exists,
        config_pending,
        settings_loaded,
    } = resolved;

    let mut layout = match restored_session.as_ref() {
        Some(sess) => PaneLayout {
            mode: sess.layout,
            split_x: sess.split_x,
            split_y: sess.split_y,
        },
        None => PaneLayout::new(config.layout),
    };
    layout.split_x = layout.split_x.clamp(0.15, 0.85);
    layout.split_y = layout.split_y.clamp(0.15, 0.85);

    let mut menu_bar: Option<Menu> = None;
    let initial_menu = build_menu_bar(layout.mode, &settings.folder_sets)?;
    replace_window_menu(main_hwnd, &mut menu_bar, initial_menu)?;

    let client = get_client_rect(main_hwnd);
    let client_w = (client.right - client.left).max(0);
    let client_h = (client.bottom - client.top).max(0);

    let default_dir = WidePath::default_start_dir();
    let mut saved_paths = config.paths;
    if let Some(ref sess) = restored_session {
        saved_paths.clear();
        for sp in &sess.panes {
            if let Some(t) = sp.tabs.get(sp.active_tab).or_else(|| sp.tabs.first()) {
                saved_paths.push(t.path.clone());
            }
        }
    }
    while saved_paths.len() < 4 {
        saved_paths.push(default_dir.clone());
    }

    let geom = layout.compute(client_w, client_h, theme.splitter_px);
    let visible_panes = geom.panes.len();
    let active_pane = restored_session
        .as_ref()
        .map_or(0, |s| s.active_pane.min(visible_panes.saturating_sub(1)));

    #[cfg(test)]
    let mut perf = config.perf_override.or_else(crate::perf::Probe::from_env);
    #[cfg(not(test))]
    let mut perf = crate::perf::Probe::from_env();

    // Create initial panes BEFORE installing `APP` in thread-local storage (zero re-entrancy).
    let mut panes = Vec::with_capacity(visible_panes);
    let mut next_pane_id = 1usize;
    let mut next_tab_id = 1u64;
    let mut tab_use_seq = 0u64;

    let mut deferred_session_panes: Vec<Option<SessionPane>> = vec![None; 4];
    let mut session_panes_iter: Vec<Option<SessionPane>> = vec![None; 4];
    if let Some(sess) = restored_session {
        for (i, sp) in sess.panes.into_iter().take(4).enumerate() {
            if i < visible_panes {
                session_panes_iter[i] = Some(sp);
            } else {
                deferred_session_panes[i] = Some(sp);
            }
        }
    }

    for (idx, &r) in geom.panes.iter().enumerate() {
        let win_rc = to_win_rect(r);
        let nav_metrics = NavBarMetrics::from_theme(&theme);
        let restored_pane = session_panes_iter[idx].take();
        let is_restored = restored_pane.is_some();

        let (pane_tabs, col_widths) = if let Some(sp) = restored_pane {
            let mut tabs_vec = Vec::with_capacity(sp.tabs.len());
            for st in sp.tabs {
                tab_use_seq += 1;
                let mut tab = Tab::new(next_tab_id, st.path, tab_use_seq);
                tab.view = View::with_spec(st.sort);
                next_tab_id += 1;
                tabs_vec.push(tab);
            }
            let pt = PaneTabs::from_tabs(tabs_vec, sp.active_tab).unwrap_or_else(|| {
                tab_use_seq += 1;
                let t = Tab::new(next_tab_id, default_dir.clone(), tab_use_seq);
                next_tab_id += 1;
                PaneTabs::new(t)
            });
            (pt, sp.columns.clamped())
        } else {
            let path = saved_paths
                .get(idx)
                .cloned()
                .unwrap_or_else(|| default_dir.clone());
            tab_use_seq += 1;
            let first_tab = Tab::new(next_tab_id, path, tab_use_seq);
            next_tab_id += 1;
            (PaneTabs::new(first_tab), ColumnWidths::default())
        };

        let active_tab_clone = pane_tabs.active_tab().clone();
        // SAFETY: `address_edit_wndproc` and `theme.font` stay valid for the lifetime of the pane.
        let mut pane = unsafe {
            Pane::create(
                next_pane_id,
                main_hwnd,
                win_rc,
                active_tab_clone,
                idx == active_pane,
                nav_metrics,
                theme.font.as_raw(),
                address_edit_wndproc,
            )?
        };
        pane.tabs = pane_tabs;
        pane.column_widths = col_widths;

        let active_path = pane.path().clone();
        if is_restored && active_path.is_network() {
            // §2.5: never touch the network at startup; restored network paths load lazily.
            pane.deferred_network = true;
            pane.loading = false;
        } else {
            if idx == 0
                && let Some(p) = perf.as_mut()
            {
                p.on_nav_start();
            }
            let gen_id = pane.begin_navigate(active_path.clone(), false);
            pane.arm_slow_timer(&active_path, config.slow_net_ms);
            let watch_reg = if !active_path.is_network() {
                Some(watcher.registrar())
            } else {
                None
            };
            pane.cancel = Some(io_pool.submit_with_watch(pane.id, gen_id, active_path, watch_reg));
        }
        panes.push(pane);
        next_pane_id += 1;
    }

    let save_session_on_exit = persistence_enabled && !is_soak;
    let active_pane_hwnd = panes.get(active_pane).map(Pane::hwnd);
    #[cfg(feature = "soak")]
    let soak_runner = config.soak.map(crate::soak::SoakRunner::new);
    #[cfg(feature = "soak")]
    let has_soak = soak_runner.is_some();

    let app = App {
        panes,
        menu_bar,
        icons,
        perf,
        #[cfg(feature = "soak")]
        soak: soak_runner,
        config_worker: Some(config_worker),
        config_paths,
        resolve_default_config: config.resolve_default_config,
        config_pending,
        settings_loaded,
        session_baseline: None,
        saved_session_exists,
        settings_save_in_flight: false,
        cli_override: config.cli_override,
        user_interacted: false,
        show_window: show,
        settings,
        settings_write_protected,
        session_write_protected,
        save_session_on_exit,
        deferred_session_panes,
        visible_panes,
        closed_tabs: ClosedTabHistory::new(),
        next_tab_id,
        tab_use_seq,
        slow_net_ms: config.slow_net_ms,
        main_hwnd,
        alive,
        theme,
        layout,
        saved_paths,
        active_pane,
        next_pane_id,
        watcher,
        io_pool,
        file_ops,
        file_op_completions: 0,
        last_file_op_ok: true,
        last_file_op_summary: String::new(),
        file_op_banner: FileOpBanner::Hidden,
        clipboard: None,
        drag: None,
        next_capture_id: 1,
        pending_captures: Vec::new(),
        issued: IssuedOps::default(),
        confirm_open: false,
        dragging_splitter: None,
        hover_splitter: None,
        dragging_col: None,
        client_w,
        client_h,
        cursor_we: SharedCursor::size_we()?,
        cursor_ns: SharedCursor::size_ns()?,
        cursor_all: SharedCursor::size_all()?,
    };

    APP.with_borrow_mut(|slot| *slot = Some(app));
    DEFERRED.with(|d| d.reset(raw_hwnd as isize));
    config_hwnd_slot.store(raw_hwnd, Ordering::Release);
    if config_pending {
        // Post once in case `StartupLoaded` arrived between our last `try_recv()` and storing
        // `config_hwnd_slot`.
        post_message(main_hwnd, WM_APP_CONFIG, WPARAM(0), LPARAM(0));
    }
    if show {
        if start_maximized {
            main_window.show_maximized();
        } else {
            main_window.show();
        }
        if let Some(h) = active_pane_hwnd {
            set_focus_if_foreground(main_hwnd, h);
        }
    }
    // Baseline after `show` so the placement (incl. `maximized`) matches what close would save.
    APP.with_borrow_mut(|slot| {
        if let Some(app) = slot.as_mut() {
            app.session_baseline = app.session_toml();
        }
    });
    #[cfg(feature = "soak")]
    if has_soak {
        SOAK_FAILED.store(false, Ordering::Release);
        post_message(main_hwnd, WM_APP_SOAK, WPARAM(0), LPARAM(0));
    }
    Ok(main_window)
}

/// Entry point for the interactive GUI application.
pub fn run(config: StartupConfig) -> Result<(), WinError> {
    // STA on the UI thread: COM then delivers UI Automation calls to this thread (§1.2).
    let _com = ComInit::sta()?;
    let _main_window = create_main_window(config, true)?;
    run_message_loop();
    let leftover = APP.with_borrow_mut(|slot| slot.take());
    drop(leftover);
    qx_win::uia::disconnect_all();
    Ok(())
}

/// Switches between 1-4 pane layouts, hiding/showing existing panes without HWND destroy/create
/// churn (preserving tabs & history and avoiding OS threadpool/memory churn on layout switches).
fn switch_layout(new_mode: LayoutMode) {
    switch_layout_internal(new_mode, true);
}

fn switch_layout_internal(new_mode: LayoutMode, user_initiated: bool) {
    close_all_inline_renames();
    struct LayoutPlan {
        main_hwnd: HWND,
        nav_metrics: NavBarMetrics,
        edit_font: windows::Win32::Graphics::Gdi::HFONT,
        to_hide: Vec<HWND>,
        to_show: Vec<HWND>,
        to_create: Vec<(usize, PaneTabs, ColumnWidths, bool, RECT)>,
    }

    let plan = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        if user_initiated {
            app.user_interacted = true;
        }
        let target_count = new_mode.pane_count();
        if app.layout.mode == new_mode && app.visible_panes == target_count {
            return None;
        }
        for (i, p) in app.panes.iter().enumerate() {
            if i < app.saved_paths.len() {
                app.saved_paths[i] = p.path().clone();
            }
        }
        app.layout.set_mode(new_mode);
        let old_visible = app.visible_panes;
        app.visible_panes = target_count;

        let geom = app
            .layout
            .compute(app.client_w, app.pane_area_height(), app.theme.splitter_px);

        let mut to_hide = Vec::new();
        for idx in target_count..app.panes.len() {
            if app.panes[idx].visible {
                let pane_id = app.panes[idx].id;
                app.panes[idx].hide_resources();
                app.io_pool.cancel_pane(pane_id);
                to_hide.push(app.panes[idx].hwnd());
            }
        }

        let mut to_show = Vec::new();
        for idx in old_visible..target_count.min(app.panes.len()) {
            if !app.panes[idx].visible {
                app.panes[idx].visible = true;
                to_show.push(app.panes[idx].hwnd());
            }
        }

        let mut to_create = Vec::new();
        for idx in app.panes.len()..target_count {
            let id = app.next_pane_id;
            app.next_pane_id += 1;
            let restored = app
                .deferred_session_panes
                .get_mut(idx)
                .and_then(Option::take);
            let (pane_tabs, col_widths, is_restored) = if let Some(sp) = restored {
                let mut tabs_vec = Vec::with_capacity(sp.tabs.len());
                for st in sp.tabs {
                    let mut t = app.next_tab(st.path);
                    t.view = View::with_spec(st.sort);
                    tabs_vec.push(t);
                }
                let pt = PaneTabs::from_tabs(tabs_vec, sp.active_tab)
                    .unwrap_or_else(|| PaneTabs::new(app.next_tab(WidePath::default_start_dir())));
                (pt, sp.columns.clamped(), true)
            } else {
                let path = app
                    .saved_paths
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(WidePath::default_start_dir);
                (
                    PaneTabs::new(app.next_tab(path)),
                    ColumnWidths::default(),
                    false,
                )
            };
            let rc = to_win_rect(geom.panes.get(idx).copied().unwrap_or_default());
            to_create.push((id, pane_tabs, col_widths, is_restored, rc));
        }

        if app.active_pane >= target_count {
            app.active_pane = target_count.saturating_sub(1);
        }
        for (i, p) in app.panes.iter_mut().enumerate() {
            p.set_active(i == app.active_pane);
        }

        Some(LayoutPlan {
            main_hwnd: app.main_hwnd,
            nav_metrics: NavBarMetrics::from_theme(&app.theme),
            edit_font: app.theme.font.as_raw(),
            to_hide,
            to_show,
            to_create,
        })
    });

    let Some(plan) = plan else {
        return;
    };

    check_window_menu_radio(
        plan.main_hwnd,
        CMD_LAYOUT_1 as u32,
        CMD_LAYOUT_4 as u32,
        layout_to_cmd(new_mode),
    );

    // Hide excess panes OUTSIDE any `APP` borrow.
    for h in &plan.to_hide {
        // SAFETY: Valid owned child HWND.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                *h,
                windows::Win32::UI::WindowsAndMessaging::SW_HIDE,
            );
        }
    }

    // Lazily create any never-created pane slots OUTSIDE `APP` borrow, reusing `app.theme.font`
    // directly (zero temporary GDI allocation, zero `SendMessageW` inside `APP` borrow).
    let mut created = Vec::with_capacity(plan.to_create.len());
    for (id, pane_tabs, col_widths, is_restored, rc) in plan.to_create {
        let active_tab_clone = pane_tabs.active_tab().clone();
        // SAFETY: `address_edit_wndproc` and `plan.edit_font` stay valid for the app's lifetime.
        match unsafe {
            Pane::create(
                id,
                plan.main_hwnd,
                rc,
                active_tab_clone,
                false,
                plan.nav_metrics,
                plan.edit_font,
                address_edit_wndproc,
            )
        } {
            Ok(mut p) => {
                p.tabs = pane_tabs;
                p.column_widths = col_widths;
                if is_restored && p.path().is_network() {
                    p.deferred_network = true;
                }
                created.push(p);
            }
            Err(e) => log::error!("failed to create pane window: {e}"),
        }
    }

    // Attach newly created panes and refresh revealed panes.
    let (moves, syncs, active_hwnd) = APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return (Vec::new(), Vec::new(), None);
        };
        let mut syncs = Vec::new();
        let first_new = app.panes.len();
        app.panes.extend(created);
        // Start load + watch for newly created panes (skipping deferred network paths).
        for idx in first_new..app.panes.len() {
            if app.panes[idx].deferred_network {
                continue;
            }
            let path = app.panes[idx].path().clone();
            if let Some(s) = app.start_pane_navigate(idx, path, false) {
                syncs.push(s);
            }
        }
        // Re-arm watch & refresh for revealed panes that were previously hidden.
        for &shown_h in &plan.to_show {
            if let Some(idx) = app.panes.iter().position(|p| p.hwnd() == shown_h) {
                if app.panes[idx].deferred_network {
                    continue;
                }
                if app.panes[idx].active_tab().listing_loaded {
                    if let Some(s) = app.start_pane_background_refresh(idx) {
                        syncs.push(s);
                    }
                } else {
                    let path = app.panes[idx].path().clone();
                    if let Some(s) = app.start_pane_navigate(idx, path, false) {
                        syncs.push(s);
                    }
                }
            }
        }
        app.evict_hidden_tabs();
        for (i, p) in app.panes.iter_mut().enumerate() {
            p.set_active(i == app.active_pane);
        }
        let geom = app
            .layout
            .compute(app.client_w, app.pane_area_height(), app.theme.splitter_px);
        let moves: Vec<(HWND, RECT)> = app
            .panes
            .iter()
            .take(app.visible_panes)
            .zip(geom.panes.iter())
            .map(|(p, &r)| (p.hwnd(), to_win_rect(r)))
            .collect();
        let active_h = app.panes.get(app.active_pane).map(Pane::hwnd);
        (moves, syncs, active_h)
    });

    for h in &plan.to_show {
        // SAFETY: Valid owned child HWND.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                *h,
                windows::Win32::UI::WindowsAndMessaging::SW_SHOW,
            );
        }
    }
    defer_window_positions(&moves);
    for s in syncs {
        s.apply();
    }
    invalidate_rect(plan.main_hwnd, None);
    for &(h, _) in &moves {
        invalidate_rect(h, None);
    }
    if let Some(h) = active_hwnd {
        set_focus_if_foreground(plan.main_hwnd, h);
    }
}

/// Repositions all visible panes to match the current `PaneLayout` and client size.
fn reposition_panes() {
    let (main_hwnd, moves) = APP.with_borrow(|slot| {
        let Some(app) = slot.as_ref() else {
            return (HWND::default(), Vec::new());
        };
        let geom = app
            .layout
            .compute(app.client_w, app.pane_area_height(), app.theme.splitter_px);
        let moves: Vec<(HWND, RECT)> = app
            .panes
            .iter()
            .take(app.visible_panes)
            .zip(geom.panes.iter())
            .map(|(p, &r)| (p.hwnd(), to_win_rect(r)))
            .collect();
        (app.main_hwnd, moves)
    });
    defer_window_positions(&moves);
    if !main_hwnd.is_invalid() {
        invalidate_rect(main_hwnd, None);
    }
}

fn navigate_pane(pane_index: usize, new_path: WidePath, record_history: bool) {
    close_all_inline_renames();
    let sync = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        app.user_interacted = true;
        app.start_pane_navigate(pane_index, new_path, record_history)
    });
    if let Some(s) = sync {
        s.apply();
    }
}

fn go_back(pane_index: usize) {
    let target = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        app.user_interacted = true;
        let pane = app.panes.get_mut(pane_index)?;
        let cur = pane.path().clone();
        pane.active_tab_mut().history.go_back(cur)
    });
    if let Some(path) = target {
        navigate_pane(pane_index, path, false);
    }
}

fn go_forward(pane_index: usize) {
    let target = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        app.user_interacted = true;
        let pane = app.panes.get_mut(pane_index)?;
        let cur = pane.path().clone();
        pane.active_tab_mut().history.go_forward(cur)
    });
    if let Some(path) = target {
        navigate_pane(pane_index, path, false);
    }
}

fn go_up(pane_index: usize) {
    let parent = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        app.user_interacted = true;
        app.panes.get(pane_index)?.path().parent()
    });
    if let Some(p) = parent {
        navigate_pane(pane_index, p, true);
    }
}

fn refresh_pane(pane_index: usize) {
    let sync = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        app.user_interacted = true;
        let pane = app.panes.get(pane_index)?;
        if pane.active_tab().listing_loaded {
            app.start_pane_background_refresh(pane_index)
        } else {
            let path = pane.path().clone();
            app.start_pane_navigate(pane_index, path, false)
        }
    });
    if let Some(s) = sync {
        s.apply();
    }
}

fn cancel_pane_load(pane_index: usize) {
    let sync = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        let pane = app.panes.get_mut(pane_index)?;
        if !pane.loading {
            pane.type_to_find.clear();
            return None;
        }
        let gen_id = pane.generation;
        pane.cancel_load();
        let sc = pane.apply_cancelled(gen_id, &app.theme);
        Some(PaneUiSync {
            scroll: sc,
            address_rect: None,
            address_text: None,
            invalidate: Some(pane.hwnd()),
        })
    });
    if let Some(s) = sync {
        s.apply();
    }
}

fn open_tab_in_pane(pane_index: usize, explicit_path: Option<WidePath>) {
    let sync = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        app.user_interacted = true;
        if pane_index >= app.panes.len() {
            return None;
        }
        let path = explicit_path.unwrap_or_else(|| app.panes[pane_index].path().clone());
        let tab = app.next_tab(path.clone());
        app.panes[pane_index].tabs.open_tab(tab);
        let sync = app.start_pane_navigate(pane_index, path, false);
        app.evict_hidden_tabs();
        sync
    });
    if let Some(s) = sync {
        s.apply();
    }
}

fn reopen_closed_tab(pane_index: usize) {
    let path = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        app.user_interacted = true;
        app.closed_tabs.pop()
    });
    if let Some(p) = path {
        open_tab_in_pane(pane_index, Some(p));
    }
}

fn close_tab_in_pane(pane_index: usize, tab_index: usize) {
    close_all_inline_renames();
    let sync = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        app.user_interacted = true;
        let pane = app.panes.get_mut(pane_index)?;
        let was_active = pane.tabs.active_index() == tab_index;
        let closed_path = pane.tabs.close_tab(tab_index)?;
        app.closed_tabs.push(closed_path);

        if was_active {
            let seq = app.bump_use_seq();
            let pane = app.panes.get_mut(pane_index)?;
            pane.active_tab_mut().last_used_seq = seq;
            pane.type_to_find.clear();
            pane.last_painted_scroll_y = None;
            let loaded = pane.active_tab().listing_loaded;
            if loaded {
                app.start_pane_background_refresh(pane_index)
            } else {
                let path = pane.path().clone();
                app.start_pane_navigate(pane_index, path, false)
            }
        } else {
            let pane = app.panes.get_mut(pane_index)?;
            pane.full_repaint = true;
            Some(PaneUiSync {
                scroll: None,
                address_rect: None,
                address_text: None,
                invalidate: Some(pane.hwnd()),
            })
        }
    });
    if let Some(s) = sync {
        s.apply();
    }
}

fn switch_tab_in_pane(pane_index: usize, tab_index: usize) {
    close_all_inline_renames();
    let sync = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        app.user_interacted = true;
        let seq = app.bump_use_seq();
        let pane = app.panes.get_mut(pane_index)?;
        if !pane.tabs.select_tab(tab_index, seq) {
            return None;
        }
        pane.type_to_find.clear();
        pane.last_painted_scroll_y = None;
        let loaded = pane.active_tab().listing_loaded;
        let sync = if loaded {
            // Instant display of in-memory listing (<= 16 ms B5) + cheap background refresh (§2.4).
            app.start_pane_background_refresh(pane_index)
        } else {
            let path = pane.path().clone();
            app.start_pane_navigate(pane_index, path, false)
        };
        app.evict_hidden_tabs();
        sync
    });
    if let Some(s) = sync {
        s.apply();
    }
}

fn cycle_tab_in_pane(pane_index: usize, forward: bool) {
    let target = APP.with_borrow(|slot| {
        let app = slot.as_ref()?;
        let pane = app.panes.get(pane_index)?;
        let len = pane.tabs.len();
        if len <= 1 {
            return None;
        }
        let cur = pane.tabs.active_index();
        let next = if forward {
            (cur + 1) % len
        } else if cur == 0 {
            len - 1
        } else {
            cur - 1
        };
        Some(next)
    });
    if let Some(idx) = target {
        switch_tab_in_pane(pane_index, idx);
    }
}

fn focus_address_bar(pane_index: usize) {
    let edit_hwnd = APP.with_borrow(|slot| {
        let app = slot.as_ref()?;
        Some(app.panes.get(pane_index)?.edit_hwnd())
    });
    if let Some(h) = edit_hwnd {
        set_focus(h);
        // SAFETY: `h` is our owned child EDIT control.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::SendMessageW(
                h,
                windows::Win32::UI::Controls::EM_SETSEL,
                Some(WPARAM(0)),
                Some(LPARAM(-1)),
            );
        }
    }
}

fn submit_address_bar_for_pane_id(pane_id: usize, raw_utf16: &[u16]) {
    // Trim leading/trailing ASCII whitespace unless the user typed an explicit verbatim `\\?\` path.
    let ext_prefix = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let trimmed = if raw_utf16.starts_with(&ext_prefix) {
        raw_utf16
    } else {
        let start = raw_utf16
            .iter()
            .position(|&c| c != b' ' as u16 && c != b'\t' as u16)
            .unwrap_or(raw_utf16.len());
        let end = raw_utf16
            .iter()
            .rposition(|&c| c != b' ' as u16 && c != b'\t' as u16)
            .map_or(start, |p| p + 1);
        &raw_utf16[start..end]
    };

    let pane_info = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        app.user_interacted = true;
        let idx = app.panes.iter().position(|p| p.id == pane_id)?;
        Some((idx, app.panes[idx].hwnd()))
    });
    let Some((pane_index, pane_hwnd)) = pane_info else {
        return;
    };

    if trimmed.is_empty() {
        restore_address_bar_text(pane_index);
        set_focus(pane_hwnd);
        return;
    }

    // Pure lexical normalization (`GetFullPathNameW`); never touches disk or network on UI thread!
    match WidePath::from_utf16(trimmed) {
        Ok(path) => {
            navigate_pane(pane_index, path, true);
        }
        Err(err) => {
            let sync = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                let pane = app.panes.get_mut(pane_index)?;
                let gen_id = pane.generation;
                let sc = pane.apply_error(gen_id, &err.to_string(), &app.theme);
                Some(PaneUiSync {
                    scroll: sc,
                    address_rect: None,
                    address_text: None,
                    invalidate: Some(pane.hwnd()),
                })
            });
            if let Some(s) = sync {
                s.apply();
            }
        }
    }
    set_focus(pane_hwnd);
}

fn restore_address_bar_text(pane_index: usize) {
    let sync = APP.with_borrow(|slot| {
        let app = slot.as_ref()?;
        let pane = app.panes.get(pane_index)?;
        Some(PaneUiSync {
            scroll: None,
            address_rect: None,
            address_text: pane.address_text_sync(),
            invalidate: None,
        })
    });
    if let Some(s) = sync {
        s.apply();
    }
}

fn activate_pane(pane_index: usize, focus_list: bool) {
    let (dirty, target_hwnd, refresh_sync) = APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return (Vec::new(), None, None);
        };
        if pane_index >= app.visible_panes || pane_index >= app.panes.len() {
            return (Vec::new(), None, None);
        }
        let switched = app.active_pane != pane_index;
        app.active_pane = pane_index;
        let mut changed = Vec::new();
        for (i, p) in app.panes.iter_mut().enumerate() {
            if p.set_active(i == pane_index) {
                changed.push(p.hwnd());
            }
        }
        let target_h = Some(app.panes[pane_index].hwnd());
        // §2.4: Network locations (UNC and mapped remote drives) skip watching; re-enumerate on activation.
        let net_refresh = if switched
            && app.panes[pane_index].path().is_network()
            && !app.panes[pane_index].loading
            && !app.panes[pane_index].deferred_network
        {
            app.start_pane_background_refresh(pane_index)
        } else {
            None
        };
        (changed, target_h, net_refresh)
    });
    if focus_list && let Some(h) = target_hwnd {
        set_focus(h);
    }
    if let Some(s) = refresh_sync {
        s.apply();
    }
    for h in dirty {
        invalidate_rect(h, None);
    }
}

fn cycle_active_pane(forward: bool) {
    let next = APP.with_borrow(|slot| {
        let app = slot.as_ref()?;
        let count = app.visible_panes.min(app.panes.len());
        if count <= 1 {
            return None;
        }
        let cur = app.active_pane.min(count - 1);
        let n = if forward {
            (cur + 1) % count
        } else if cur == 0 {
            count - 1
        } else {
            cur - 1
        };
        Some(n)
    });
    if let Some(idx) = next {
        activate_pane(idx, true);
    }
}

fn drain_io_events() {
    let mut syncs = Vec::new();
    let mut ui_syncs = Vec::new();
    APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return;
        };
        while let Some(ev) = app.io_pool.try_recv() {
            match ev {
                LoadEvent::WatchArmed {
                    pane_id,
                    generation,
                    watch,
                } => {
                    if let Some(p) = app.panes.iter_mut().find(|p| p.id == pane_id) {
                        p.attach_watch(generation, watch);
                    }
                }
                LoadEvent::Batch {
                    pane_id,
                    generation,
                    chunk,
                    is_first,
                } => {
                    if let Some(p) = app.panes.iter_mut().find(|p| p.id == pane_id)
                        && let Some(s) = p.apply_batch(generation, chunk, is_first, &app.theme)
                    {
                        syncs.push(s);
                    }
                }
                LoadEvent::Complete {
                    pane_id,
                    generation,
                    chunk,
                    was_streamed,
                } => {
                    if let Some(idx) = app.panes.iter().position(|p| p.id == pane_id) {
                        let applied = app.panes[idx].apply_complete(
                            generation,
                            chunk,
                            was_streamed,
                            &app.theme,
                        );
                        if let Some(s) = applied {
                            syncs.push(s);
                            // Reconcile any watch changes observed while baseline enumeration ran.
                            if let Some(reconcile) = app.panes[idx].take_pending_watch_reconcile() {
                                match reconcile {
                                    PendingWatchReconcile::FullRefresh => {
                                        if let Some(u) = app.start_pane_background_refresh(idx) {
                                            ui_syncs.push(u);
                                        }
                                    }
                                    PendingWatchReconcile::Delta(names) => {
                                        let path = app.panes[idx].path().clone();
                                        let seq = app.panes[idx].begin_delta();
                                        let _tok = app
                                            .io_pool
                                            .submit_delta(pane_id, generation, seq, path, names);
                                    }
                                }
                            }
                        }
                    }
                }
                LoadEvent::Delta {
                    pane_id,
                    generation,
                    delta_seq,
                    updates,
                } => {
                    if let Some(idx) = app.panes.iter().position(|p| p.id == pane_id) {
                        let (accepted, sync) =
                            app.panes[idx].apply_delta(generation, delta_seq, &updates, &app.theme);
                        if let Some(s) = sync {
                            syncs.push(s);
                        }
                        if accepted
                            && !app.panes[idx].loading
                            && let Some(reconcile) = app.panes[idx].take_pending_watch_reconcile()
                        {
                            match reconcile {
                                PendingWatchReconcile::FullRefresh => {
                                    if let Some(u) = app.start_pane_background_refresh(idx) {
                                        ui_syncs.push(u);
                                    }
                                }
                                PendingWatchReconcile::Delta(names) => {
                                    let path = app.panes[idx].path().clone();
                                    let next_seq = app.panes[idx].begin_delta();
                                    let _tok = app
                                        .io_pool
                                        .submit_delta(pane_id, generation, next_seq, path, names);
                                }
                            }
                        }
                    }
                }
                LoadEvent::SelectionCaptured {
                    request_id,
                    identities,
                    ..
                } => {
                    let Some(pos) = app
                        .pending_captures
                        .iter()
                        .position(|e| e.request_id == request_id)
                    else {
                        continue;
                    };
                    let entry = app.pending_captures.swap_remove(pos);
                    match entry.store {
                        CaptureStore::None => {}
                        CaptureStore::Clipboard => {
                            if let Some(ref mut clip) = app.clipboard
                                && clip.capture_id == request_id
                            {
                                clip.expected_identities = Some(identities.clone());
                            }
                        }
                        CaptureStore::InlineRename { pane_id } => {
                            if let Some(pane) = app.panes.iter_mut().find(|p| p.id == pane_id)
                                && let Some(ref mut ren) = pane.rename_edit
                                && ren.capture_id == request_id
                            {
                                ren.expected_identity = Some(identities.first().copied().flatten());
                            }
                        }
                        CaptureStore::InternalDrag => {
                            if let Some(ref mut drag) = app.drag
                                && drag.capture_id == Some(request_id)
                            {
                                drag.expected_identities = Some(identities.clone());
                            }
                        }
                    }
                    app.issued.fill(request_id, &identities);
                }
                LoadEvent::Error {
                    pane_id,
                    generation,
                    error,
                } => {
                    let msg = error.format_lang(app.settings.lang);
                    if let Some(p) = app.panes.iter_mut().find(|p| p.id == pane_id)
                        && let Some(s) = p.apply_error(generation, &msg, &app.theme)
                    {
                        syncs.push(s);
                    }
                }
                LoadEvent::Cancelled {
                    pane_id,
                    generation,
                } => {
                    if let Some(p) = app.panes.iter_mut().find(|p| p.id == pane_id)
                        && let Some(s) = p.apply_cancelled(generation, &app.theme)
                    {
                        syncs.push(s);
                    }
                }
            }
        }
    });
    for s in syncs {
        s.apply();
        invalidate_rect(s.hwnd, None);
    }
    for u in ui_syncs {
        u.apply();
    }
    pump_issued_ops();
    #[cfg(feature = "soak")]
    wake_soak_if_active();
}

fn drain_watch_events() {
    let mut syncs = Vec::new();
    APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return;
        };
        while let Some(ev) = app.watcher.try_recv() {
            match ev {
                WatchEvent::Delta {
                    pane_id,
                    generation,
                    names,
                } => {
                    if let Some(idx) = app.panes.iter().position(|p| {
                        p.id == pane_id
                            && p.visible
                            && !p.deferred_network
                            && p.generation == generation
                    }) {
                        if app.panes[idx].loading || app.panes[idx].delta_in_flight {
                            // Baseline enumeration or an earlier delta batch for this generation is
                            // still running; buffer and coalesce changed names so only one delta
                            // batch runs at a time per pane and newer deletions cannot be
                            // overwritten by an older batch.
                            app.panes[idx].buffer_watch_names(names);
                        } else {
                            let path = app.panes[idx].path().clone();
                            let seq = app.panes[idx].begin_delta();
                            let _tok = app
                                .io_pool
                                .submit_delta(pane_id, generation, seq, path, names);
                        }
                    }
                }
                WatchEvent::FullRefresh {
                    pane_id,
                    generation,
                } => {
                    if let Some(idx) = app.panes.iter().position(|p| {
                        p.id == pane_id
                            && p.visible
                            && !p.deferred_network
                            && p.generation == generation
                    }) {
                        if app.panes[idx].loading {
                            app.panes[idx].pending_watch_full_refresh = true;
                        } else if let Some(s) = app.start_pane_background_refresh(idx) {
                            syncs.push(s);
                        }
                    }
                }
            }
        }
    });
    for s in syncs {
        s.apply();
    }
}

/// Maps global keyboard shortcuts (`Ctrl+1..4`, `Ctrl+T/W/Tab/L`, `Alt+Left/Right/Up/D`, `Tab`,
/// and file-operation shortcuts when not inside an `EDIT` control) to a `WM_COMMAND` ID.
fn match_global_shortcut(vk: u16, is_sys: bool, in_edit: bool) -> Option<usize> {
    let ctrl = is_key_down(VK_CONTROL.0);
    let shift = is_key_down(VK_SHIFT.0);
    let alt = is_sys || is_key_down(VK_MENU.0);

    if alt && !ctrl {
        return match vk {
            k if k == VK_LEFT.0 => Some(CMD_NAV_BACK),
            k if k == VK_RIGHT.0 => Some(CMD_NAV_FORWARD),
            k if k == VK_UP.0 => Some(CMD_NAV_UP),
            0x44 /* 'D' */ => Some(CMD_FOCUS_ADDRESS),
            _ => None,
        };
    }

    if ctrl && !alt {
        return match vk {
            0x31 => Some(CMD_LAYOUT_1),
            0x32 if shift => Some(CMD_LAYOUT_2V),
            0x32 => Some(CMD_LAYOUT_2H),
            0x33 => Some(CMD_LAYOUT_3),
            0x34 => Some(CMD_LAYOUT_4),
            0x54 /* 'T' */ if shift => Some(CMD_TAB_REOPEN),
            0x54 /* 'T' */ => Some(CMD_TAB_NEW),
            0x57 /* 'W' */ => Some(CMD_TAB_CLOSE),
            0x4C /* 'L' */ => Some(CMD_FOCUS_ADDRESS),
            0x4E /* 'N' */ if shift && !in_edit => Some(CMD_FILE_NEW_FOLDER),
            0x43 /* 'C' */ if !shift && !in_edit => Some(CMD_FILE_COPY),
            0x58 /* 'X' */ if !shift && !in_edit => Some(CMD_FILE_CUT),
            0x56 /* 'V' */ if !shift && !in_edit => Some(CMD_FILE_PASTE),
            0x41 /* 'A' */ if !shift && !in_edit => Some(CMD_SELECT_ALL),
            k if k == VK_TAB.0 && shift => Some(CMD_TAB_PREV),
            k if k == VK_TAB.0 => Some(CMD_TAB_NEXT),
            0x72 /* F3 */ => Some(CMD_SORT_NAME),
            0x73 /* F4 */ => Some(CMD_SORT_TYPE),
            0x74 /* F5 */ => Some(CMD_SORT_MODIFIED),
            0x75 /* F6 */ => Some(CMD_SORT_SIZE),
            _ => None,
        };
    }

    if !ctrl && !alt && !in_edit {
        if vk == VK_TAB.0 {
            return Some(if shift { CMD_PREV_PANE } else { CMD_NEXT_PANE });
        }
        if vk == VK_F2.0 && !shift {
            return Some(CMD_FILE_RENAME);
        }
        if vk == VK_DELETE.0 {
            return Some(if shift {
                CMD_FILE_DELETE_PERM
            } else {
                CMD_FILE_DELETE_RECYCLE
            });
        }
        if vk == VK_F5.0 && shift {
            return Some(CMD_FILE_COPY_OTHER_PANE);
        }
        if vk == VK_F6.0 && shift {
            return Some(CMD_FILE_MOVE_OTHER_PANE);
        }
    }

    None
}

/// Runs one scripted `xtask perf` step (only reachable with `QX_PERF_OUT` set).
fn run_perf_action(action: usize) {
    use crate::perf::Action;
    if action == Action::Navigate as usize {
        let target = APP.with_borrow(|slot| {
            let p = slot.as_ref()?.perf.as_ref()?.nav_target()?;
            WidePath::from_os_str(p.as_os_str()).ok()
        });
        if let Some(path) = target {
            navigate_pane(0, path, true);
        }
    } else if action == Action::PageDown as usize {
        let (sync, hwnd, main, at_end) = APP.with_borrow_mut(|slot| {
            let Some(app) = slot.as_mut() else {
                return (None, None, None, true);
            };
            let p = &mut app.panes[0];
            let max = p.max_scroll_y(&app.theme);
            let next = (p.scroll_y() + crate::perf::CHURN_PAGE_PX).min(max);
            let at_end = p.scroll_y() >= max;
            let sync = p.set_scroll_y(next, &app.theme);
            if at_end && let Some(probe) = app.perf.as_mut() {
                probe.churn_paged_to_end();
            }
            (sync, Some(p.hwnd()), Some(app.main_hwnd), at_end)
        });
        if let Some(s) = sync {
            s.apply();
        }
        if let Some(h) = hwnd {
            invalidate_rect(h, None);
            qx_win::user::update_window(h);
        }
        let next = if at_end {
            Action::GoBack
        } else {
            Action::PageDown
        };
        if let Some(m) = main {
            post_message(m, WM_APP_PERF, WPARAM(next as usize), LPARAM(0));
        }
    } else if action == Action::GoBack as usize {
        go_back(0);
    } else if action == Action::StartSettleTimer as usize {
        APP.with_borrow_mut(|slot| {
            if let Some(app) = slot.as_mut() {
                let t = qx_win::user::TimerGuard::start(
                    app.main_hwnd,
                    crate::perf::CHURN_TIMER_ID,
                    crate::perf::CHURN_SETTLE_MS,
                )
                .ok();
                if let Some(p) = app.perf.as_mut() {
                    p.set_settle_timer(t);
                }
            }
        });
    } else if action == Action::OpenTab as usize {
        open_tab_in_pane(0, None);
    } else if action == Action::SwitchTab as usize {
        let other = APP.with_borrow_mut(|slot| {
            let app = slot.as_mut()?;
            app.perf.as_mut()?.switch_started();
            Some(1 - app.panes.first()?.tabs.active_index().min(1))
        });
        if let Some(t) = other {
            switch_tab_in_pane(0, t);
        }
    } else if action == Action::ScrollFrame as usize {
        let (syncs, hwnds, main) = APP.with_borrow_mut(|slot| {
            let Some(app) = slot.as_mut() else {
                return (Vec::new(), Vec::new(), None);
            };
            let visible = app.visible_panes.min(app.panes.len());
            let mut syncs = Vec::new();
            let mut hwnds = Vec::new();
            for p in &mut app.panes[..visible] {
                let max = p.max_scroll_y(&app.theme).max(1);
                let next = (p.scroll_y() + crate::perf::SCROLL_PX_PER_FRAME) % max;
                if let Some(s) = p.set_scroll_y(next, &app.theme) {
                    syncs.push(s);
                }
                hwnds.push(p.hwnd());
            }
            (syncs, hwnds, Some(app.main_hwnd))
        });
        for s in syncs {
            s.apply();
        }
        for &h in &hwnds {
            invalidate_rect(h, None);
            qx_win::user::update_window(h);
        }
        qx_win::user::dwm_flush(); // pace to the compositor, as the spike did
        let more = APP.with_borrow_mut(|slot| {
            let app = slot.as_mut()?;
            let hwnd = app.main_hwnd;
            let probe = app.perf.as_mut()?;
            Some(probe.scroll_frame_done(|| qx_win::user::monitor_refresh_hz(hwnd)))
        }) == Some(true);
        if more && let Some(m) = main {
            post_message(
                m,
                WM_APP_PERF,
                WPARAM(Action::ScrollFrame as usize),
                LPARAM(0),
            );
        }
    }
}

/// Sorts `pane_index` by `column` (the same column again flips the direction).
fn sort_pane(pane_index: usize, column: SortColumn) {
    let sync = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        app.user_interacted = true;
        let pane = app.panes.get_mut(pane_index)?;
        let s = pane.sort_by(column, &app.theme);
        Some((pane.hwnd(), s))
    });
    if let Some((hwnd, s)) = sync {
        if let Some(s) = s {
            s.apply();
        }
        invalidate_rect(hwnd, None);
    }
}

/// Closes any active inline-rename `EDIT` controls across all panes, dropping `OwnedWindow`s
/// strictly OUTSIDE `APP` borrow so `DestroyWindow` / `WM_KILLFOCUS` can never re-enter `APP`.
fn close_all_inline_renames() {
    let taken: Vec<InlineRename> = APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return Vec::new();
        };
        let list: Vec<InlineRename> = app
            .panes
            .iter_mut()
            .filter_map(Pane::take_rename_edit)
            .collect();
        for ren in &list {
            app.cancel_pending_capture(ren.capture_id);
        }
        list
    });
    drop(taken);
}

fn submit_file_op(request: FileOpRequest) {
    issue_ops(|app| {
        app.issue(
            IssuedAction::Submit {
                request,
                require_identities: false,
            },
            Need::Ready(Vec::new()),
        );
    });
}

/// Runs `f` on `App` (to issue operations), then dispatches whatever is ready, in issue order.
fn issue_ops(f: impl FnOnce(&mut App)) {
    APP.with_borrow_mut(|slot| {
        if let Some(app) = slot.as_mut() {
            f(app);
        }
    });
    pump_issued_ops();
}

/// Moves ready operations from the head of `App::issued` into the `FileOpQueue`, in issue order.
/// Stops at the first operation still waiting for its identity capture.
fn pump_issued_ops() {
    loop {
        let next = APP.with_borrow_mut(|slot| {
            let app = slot.as_mut()?;
            if app.confirm_open {
                return None;
            }
            let (action, ids) = app.issued.pop_ready()?;
            match action {
                IssuedAction::Submit {
                    request,
                    require_identities,
                } => {
                    let opts = FileOpOptions {
                        owner_hwnd_raw: app.main_hwnd.0 as usize,
                        expected_identities: ids,
                        require_identities,
                        ..Default::default()
                    };
                    let _ = app.file_ops.submit(request, opts);
                    Some(None)
                }
                IssuedAction::ConfirmPermanentDelete { items } => {
                    app.confirm_open = true;
                    Some(Some((app.main_hwnd, items, ids)))
                }
            }
        });
        match next {
            None => return,
            Some(None) => {}
            Some(Some((owner, items, ids))) => {
                confirm_and_submit_permanent_delete(owner, items, ids);
                APP.with_borrow_mut(|slot| {
                    if let Some(app) = slot.as_mut() {
                        app.confirm_open = false;
                    }
                });
            }
        }
    }
}

fn submit_file_op_verified(
    request: FileOpRequest,
    expected_identities: Vec<Option<VerifiedIdentity>>,
    require_identities: bool,
) {
    let _ = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        let opts = FileOpOptions {
            owner_hwnd_raw: app.main_hwnd.0 as usize,
            expected_identities,
            require_identities,
            ..Default::default()
        };
        Some(app.file_ops.submit(request, opts))
    });
}

/// Shows a warning summary in the file-op strip (from the UI thread, outside any `APP` borrow).
fn show_warning_banner(text: &str) {
    let main_hwnd = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        let was_vis = app.file_op_banner.is_visible();
        app.file_op_banner = FileOpBanner::Summary {
            text: text.encode_utf16().collect(),
            is_warning: true,
            unmoved_created_copies: Vec::new(),
        };
        Some((app.main_hwnd, !was_vis))
    });
    if let Some((hwnd, layout_changed)) = main_hwnd {
        if layout_changed {
            reposition_panes();
        } else {
            invalidate_rect(hwnd, None);
        }
    }
}

fn confirm_and_submit_permanent_delete(
    owner: HWND,
    items: Vec<(WidePath, Vec<u16>)>,
    identities: Vec<Option<VerifiedIdentity>>,
) {
    let mut verified_names: Vec<&[u16]> = Vec::new();
    let mut unverified_count = 0usize;
    for (idx, (_, name)) in items.iter().enumerate() {
        if identities.get(idx).and_then(|v| *v).is_some() {
            verified_names.push(name);
        } else {
            unverified_count += 1;
        }
    }

    if verified_names.is_empty() {
        // Never confirm or execute permanent deletion when no item's File ID could be verified.
        show_warning_banner(&format!(
            "Permanent delete skipped: could not verify identity of {unverified_count} item(s)."
        ));
        return;
    }

    let skip_note = if unverified_count > 0 {
        format!(
            "\r\n({unverified_count} item(s) without verifiable file identity will be skipped.)"
        )
    } else {
        String::new()
    };
    let msg = if verified_names.len() == 1 {
        format!(
            "Permanently delete \"{}\"?{skip_note}\r\n\r\nThis cannot be undone.",
            String::from_utf16_lossy(verified_names[0])
        )
    } else {
        format!(
            "Permanently delete {} selected items?{skip_note}\r\n\r\nThis cannot be undone.",
            verified_names.len()
        )
    };
    let Ok(title_w) = WideCString::new("Delete Permanently") else {
        return;
    };
    let Ok(msg_w) = WideCString::new(&msg) else {
        return;
    };
    if !confirm_yes_no_default_no(owner, &title_w, &msg_w) {
        return;
    }
    submit_file_op_verified(FileOpRequest::PermanentDelete { items }, identities, true);
}

fn copy_or_cut_selected(pane_index: usize, is_cut: bool) {
    APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return;
        };
        let Some(pane) = app.panes.get(pane_index) else {
            return;
        };
        let pane_id = pane.id;
        let parent = pane.path().clone();
        let local_dir = pane.listing().local_dir.clone();
        let names = pane.selected_entry_names();
        if names.is_empty() {
            return;
        }
        let items: Vec<(WidePath, Vec<u16>)> =
            names.iter().map(|n| (parent.clone(), n.clone())).collect();
        let Some(capture_id) = app.enqueue_identity_capture(
            pane_id,
            parent,
            local_dir,
            names,
            CaptureStore::Clipboard,
        ) else {
            return;
        };
        if let Some(old_clip) = app.clipboard.take() {
            app.cancel_pending_capture(old_clip.capture_id);
        }
        app.clipboard = Some(ClipboardItems {
            capture_id,
            items,
            expected_identities: None,
            is_cut,
        });
    });
}

fn paste_into_pane(pane_index: usize) {
    issue_ops(|app| {
        let Some(dst) = app.panes.get(pane_index).map(|p| p.path().clone()) else {
            return;
        };
        let Some(clip) = app.clipboard.clone() else {
            return;
        };
        if clip.items.is_empty() {
            return;
        }
        let req = if clip.is_cut {
            app.clipboard = None;
            FileOpRequest::Move {
                items: clip.items,
                dst_dir: dst,
            }
        } else {
            FileOpRequest::Copy {
                items: clip.items,
                dst_dir: dst,
            }
        };
        let need = match clip.expected_identities {
            Some(ids) => Need::Ready(ids),
            None => Need::Capture(clip.capture_id),
        };
        app.issue(
            IssuedAction::Submit {
                request: req,
                require_identities: true,
            },
            need,
        );
    });
}

fn transfer_to_other_pane(src_pane_index: usize, is_move: bool) {
    APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return;
        };
        let visible = app.visible_panes.min(app.panes.len());
        if visible < 2 || src_pane_index >= visible {
            return;
        }
        let dst_pane_index = (src_pane_index + 1) % visible;
        let Some(src_pane) = app.panes.get(src_pane_index) else {
            return;
        };
        let Some(dst_pane) = app.panes.get(dst_pane_index) else {
            return;
        };
        let pane_id = src_pane.id;
        let parent = src_pane.path().clone();
        let local_dir = src_pane.listing().local_dir.clone();
        let dst = dst_pane.path().clone();
        let names = src_pane.selected_entry_names();
        if names.is_empty() {
            return;
        }
        let items: Vec<(WidePath, Vec<u16>)> =
            names.iter().map(|n| (parent.clone(), n.clone())).collect();
        let request = if is_move {
            FileOpRequest::Move {
                items,
                dst_dir: dst,
            }
        } else {
            FileOpRequest::Copy {
                items,
                dst_dir: dst,
            }
        };
        if let Some(cid) =
            app.enqueue_identity_capture(pane_id, parent, local_dir, names, CaptureStore::None)
        {
            app.issue(
                IssuedAction::Submit {
                    request,
                    require_identities: true,
                },
                Need::Capture(cid),
            );
        }
    });
}

fn delete_selected(pane_index: usize, permanent: bool) {
    #[cfg(test)]
    tests::DELETE_CALLS.set(tests::DELETE_CALLS.get() + 1);
    APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return;
        };
        let Some(pane) = app.panes.get(pane_index) else {
            return;
        };
        let pane_id = pane.id;
        let parent = pane.path().clone();
        let local_dir = pane.listing().local_dir.clone();
        let names = pane.selected_entry_names();
        if names.is_empty() {
            return;
        }
        let items: Vec<(WidePath, Vec<u16>)> =
            names.iter().map(|n| (parent.clone(), n.clone())).collect();
        // Capture verified parent + item File IDs on an I/O worker BEFORE any confirmation dialog
        // or queue wait so the UI thread never performs synchronous filesystem I/O.
        if let Some(cid) =
            app.enqueue_identity_capture(pane_id, parent, local_dir, names, CaptureStore::None)
        {
            let action = if permanent {
                IssuedAction::ConfirmPermanentDelete { items }
            } else {
                IssuedAction::Submit {
                    request: FileOpRequest::RecycleBinDelete { items },
                    require_identities: true,
                }
            };
            app.issue(action, Need::Capture(cid));
        }
    });
}

fn trigger_new_folder(pane_index: usize) {
    close_all_inline_renames();
    let info = APP.with_borrow(|slot| {
        let app = slot.as_ref()?;
        let pane = app.panes.get(pane_index)?;
        let parent = pane.path().clone();
        let initial = unique_new_folder_name(&pane.all_entry_names());
        Some((app.main_hwnd, app.theme.dpi, parent, initial))
    });
    let Some((owner, dpi, parent, initial)) = info else {
        return;
    };
    if let Some(name) = show_new_folder_dialog(owner, dpi, &initial) {
        submit_file_op(FileOpRequest::NewFolder {
            parent,
            folder_name: name,
        });
    }
}

fn start_inline_rename(pane_index: usize) {
    close_all_inline_renames();
    let plan = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        let pane = app.panes.get_mut(pane_index)?;
        let (row, old_name, is_dir) = pane.selected_single_entry()?;
        let local_dir = pane.listing().local_dir.clone();
        let sync = pane.select_row(Some(row), &app.theme);
        let rc = pane.rename_edit_rect(row, &app.theme)?;
        let pane_id = pane.id;
        let pane_hwnd = pane.hwnd();
        let parent_path = pane.path().clone();
        let font = app.theme.font.as_raw();
        let capture_id = app.enqueue_identity_capture(
            pane_id,
            parent_path.clone(),
            local_dir,
            vec![old_name.clone()],
            CaptureStore::InlineRename { pane_id },
        )?;
        Some((
            pane_id,
            pane_hwnd,
            parent_path,
            old_name,
            is_dir,
            rc,
            font,
            sync,
            capture_id,
        ))
    });
    let Some((pane_id, pane_hwnd, parent_path, old_name, is_dir, rc, font, sync, capture_id)) =
        plan
    else {
        return;
    };
    if let Some(s) = sync {
        s.apply();
    }
    let Ok(cls) = WideCString::new("EDIT") else {
        APP.with_borrow_mut(|slot| {
            if let Some(app) = slot.as_mut() {
                app.cancel_pending_capture(capture_id);
            }
        });
        return;
    };
    let Ok(init) = WideCString::from_utf16(&old_name) else {
        APP.with_borrow_mut(|slot| {
            if let Some(app) = slot.as_mut() {
                app.cancel_pending_capture(capture_id);
            }
        });
        return;
    };
    let Ok(edit) = OwnedWindow::create(&WindowSpec {
        ex_style: WINDOW_EX_STYLE::default(),
        class_name: &cls,
        title: &init,
        style: WS_CHILD | WS_VISIBLE | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        x: rc.left,
        y: rc.top,
        width: (rc.right - rc.left).max(20),
        height: (rc.bottom - rc.top).max(16),
        parent: Some(pane_hwnd),
        child_id: Some(pane_id.saturating_add(20_000)),
        create_param: None,
    }) else {
        APP.with_borrow_mut(|slot| {
            if let Some(app) = slot.as_mut() {
                app.cancel_pending_capture(capture_id);
            }
        });
        return;
    };
    let edit_hwnd = edit.hwnd();
    set_control_font(edit_hwnd, font);
    // SAFETY: `rename_edit_wndproc` stays valid for the lifetime of `edit` and is restored in `Drop`.
    let orig_proc = unsafe { subclass_window(edit_hwnd, rename_edit_wndproc, pane_id as isize) };
    let inline = InlineRename {
        edit,
        orig_proc,
        old_name: old_name.clone(),
        parent_path,
        capture_id,
        expected_identity: None,
    };

    let (installed, main_hwnd) = APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return (Some(inline), HWND::default());
        };
        let main_h = app.main_hwnd;
        if let Some(pane) = app.panes.iter_mut().find(|p| p.id == pane_id) {
            pane.rename_edit = Some(inline);
            (None, main_h)
        } else {
            app.cancel_pending_capture(capture_id);
            (Some(inline), main_h)
        }
    });
    if let Some(uninstalled) = installed {
        drop(uninstalled);
        return;
    }

    set_focus_if_foreground(main_hwnd, edit_hwnd);
    set_edit_selection(edit_hwnd, 0, rename_stem_selection_end(&old_name, is_dir));
}

fn finish_inline_rename_for_pane_id(pane_id: usize, commit: bool, refocus_pane: bool) {
    // Read EDIT text BEFORE taking `rename_edit` out of `APP` so `rename_edit_wndproc` still
    // resolves `orig_proc` when handling synchronous `WM_GETTEXTLENGTH` / `WM_GETTEXT`.
    let edit_hwnd = if commit {
        APP.with_borrow(|slot| {
            slot.as_ref()?
                .panes
                .iter()
                .find(|p| p.id == pane_id)?
                .rename_edit
                .as_ref()
                .map(|r| r.edit.hwnd())
        })
    } else {
        None
    };
    let new_name = edit_hwnd.map(get_window_text_utf16);

    let taken = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        let pane = app.panes.iter_mut().find(|p| p.id == pane_id)?;
        let inline = pane.take_rename_edit()?;
        let pane_hwnd = pane.hwnd();
        let will_commit = new_name
            .as_ref()
            .is_some_and(|n| !n.is_empty() && n != &inline.old_name);
        if will_commit && let Some(new_name_v) = new_name.clone() {
            let need = match inline.expected_identity {
                Some(id) => Need::Ready(vec![id]),
                None => Need::Capture(inline.capture_id),
            };
            app.issue(
                IssuedAction::Submit {
                    request: FileOpRequest::Rename {
                        parent: inline.parent_path.clone(),
                        old_name: inline.old_name.clone(),
                        new_name: new_name_v,
                    },
                    require_identities: true,
                },
                need,
            );
        } else {
            app.cancel_pending_capture(inline.capture_id);
        }
        Some((pane_hwnd, inline))
    });
    let Some((pane_hwnd, inline)) = taken else {
        return;
    };
    drop(inline);

    if refocus_pane {
        set_focus(pane_hwnd);
    }
    invalidate_rect(pane_hwnd, None);
    pump_issued_ops();
}

extern "system" fn rename_edit_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if let Some(r) = handle_while_busy(WndKind::Edit, hwnd, msg, wp, lp) {
        return r;
    }
    let pane_id = get_window_user_data(hwnd) as usize;
    let orig = APP.with_borrow(|slot| {
        slot.as_ref()
            .and_then(|a| a.panes.iter().find(|p| p.id == pane_id))
            .and_then(|p| p.rename_edit.as_ref())
            .and_then(|r| r.orig_proc)
    });

    match msg {
        WM_KEYDOWN => {
            let vk = wp.0 as u16;
            if vk == VK_RETURN.0 {
                finish_inline_rename_for_pane_id(pane_id, true, true);
                return LRESULT(0);
            }
            if vk == VK_ESCAPE.0 {
                finish_inline_rename_for_pane_id(pane_id, false, true);
                return LRESULT(0);
            }
        }
        WM_CHAR => {
            let ch = wp.0 as u16;
            if ch == 0x0D || ch == 0x1B {
                return LRESULT(0);
            }
        }
        WM_KILLFOCUS => {
            finish_inline_rename_for_pane_id(pane_id, false, false);
            return LRESULT(0);
        }
        _ => {}
    }

    let gesture = edit_gesture_start(msg);
    let r = if orig.is_some() {
        // SAFETY: `orig` is the saved EDIT `WNDPROC`.
        unsafe { call_window_proc(orig, hwnd, msg, wp, lp) }
    } else {
        // SAFETY: Fallback to default window procedure.
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    };
    if let Some(g) = gesture {
        settle_gesture_capture(hwnd, g);
    }
    r
}

fn open_selected_item(pane_index: usize) {
    let target = APP.with_borrow(|slot| {
        let app = slot.as_ref()?;
        let pane = app.panes.get(pane_index)?;
        let row = pane.selected_row()?;
        pane.subfolder_path_for_row(row)
    });
    if let Some(sub) = target {
        navigate_pane(pane_index, sub, true);
    }
}

fn select_all_in_pane(pane_index: usize) {
    let hwnd = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        let pane = app.panes.get_mut(pane_index)?;
        pane.select_all();
        Some(pane.hwnd())
    });
    if let Some(h) = hwnd {
        invalidate_rect(h, None);
    }
}

fn open_windows_shell_menu(pane_index: usize, screen_pt: POINT) {
    APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return;
        };
        let Some(pane) = app.panes.get(pane_index) else {
            return;
        };
        let verified_parent = pane
            .listing()
            .local_dir
            .as_deref()
            .and_then(|d| WidePath::from_utf16(d).ok());
        let parent = verified_parent.as_ref().unwrap_or_else(|| pane.path());
        let names = pane.selected_entry_names();
        let plain_paths: Vec<WideCString> = if names.is_empty() {
            parent.plain_shell_cstr().into_iter().collect()
        } else {
            names
                .iter()
                .filter_map(|n| parent.join_child(n).plain_shell_cstr())
                .collect()
        };
        if plain_paths.is_empty() {
            return;
        }
        // Runs off the UI thread on the dedicated STA `"qx-shell"` thread (§3.3) so a slow or
        // broken third-party shell extension can never stall the main window or block shutdown.
        app.icons
            .show_context_menu(screen_pt.x, screen_pt.y, plain_paths);
    });
}

fn show_pane_context_menu(pane_index: usize, screen_pt: POINT, on_row: bool) {
    if is_key_down(VK_SHIFT.0) && on_row {
        open_windows_shell_menu(pane_index, screen_pt);
        return;
    }

    let state = APP.with_borrow(|slot| {
        let app = slot.as_ref()?;
        let pane = app.panes.get(pane_index)?;
        let sel_count = pane.active_tab().selected_count();
        let single_is_dir = sel_count == 1
            && pane
                .selected_single_entry()
                .is_some_and(|(_, _, is_dir)| is_dir);
        let has_clip = app.clipboard.is_some();
        let has_other_pane = app.visible_panes > 1;
        let has_shell_paths = pane
            .selected_entry_names()
            .iter()
            .any(|n| pane.path().join_child(n).plain_shell_cstr().is_some());
        Some((
            app.main_hwnd,
            sel_count,
            single_is_dir,
            has_clip,
            has_other_pane,
            has_shell_paths,
        ))
    });
    let Some((owner, sel_count, single_is_dir, has_clip, has_other_pane, has_shell_paths)) = state
    else {
        return;
    };

    let Ok(mut menu) = Menu::new_popup() else {
        return;
    };
    let append = |m: &mut Menu, id: usize, text: &str, enabled: bool| {
        if let Ok(w) = WideCString::new(text) {
            if enabled {
                let _ = m.append_string(id, &w);
            } else {
                let _ = m.append_disabled_string(id, &w);
            }
        }
    };

    if on_row && sel_count > 0 {
        if single_is_dir {
            append(&mut menu, CMD_OPEN_ITEM, "&Open\tEnter", true);
            let _ = menu.append_separator();
        }
        append(&mut menu, CMD_FILE_COPY, "&Copy\tCtrl+C", true);
        append(&mut menu, CMD_FILE_CUT, "Cu&t\tCtrl+X", true);
        append(&mut menu, CMD_FILE_PASTE, "&Paste\tCtrl+V", has_clip);
        if has_other_pane {
            append(
                &mut menu,
                CMD_FILE_COPY_OTHER_PANE,
                "Copy to Other Pane\tShift+F5",
                true,
            );
            append(
                &mut menu,
                CMD_FILE_MOVE_OTHER_PANE,
                "Move to Other Pane\tShift+F6",
                true,
            );
        }
        let _ = menu.append_separator();
        append(&mut menu, CMD_FILE_RENAME, "&Rename\tF2", sel_count == 1);
        append(&mut menu, CMD_FILE_DELETE_RECYCLE, "&Delete\tDel", true);
        append(
            &mut menu,
            CMD_FILE_DELETE_PERM,
            "Delete &Permanently\tShift+Del",
            true,
        );
        let _ = menu.append_separator();
        append(
            &mut menu,
            CMD_FILE_NEW_FOLDER,
            "New &Folder\tCtrl+Shift+N",
            true,
        );
        if has_shell_paths {
            let _ = menu.append_separator();
            append(
                &mut menu,
                CMD_WINDOWS_MENU,
                "&Windows menu...\tShift+Right-Click",
                true,
            );
        }
    } else {
        append(&mut menu, CMD_FILE_PASTE, "&Paste\tCtrl+V", has_clip);
        append(
            &mut menu,
            CMD_FILE_NEW_FOLDER,
            "New &Folder\tCtrl+Shift+N",
            true,
        );
        append(&mut menu, CMD_NAV_REFRESH, "&Refresh\tF5", true);
    }

    if let Some(cmd) = menu.track_popup(owner, screen_pt.x, screen_pt.y) {
        if cmd == CMD_WINDOWS_MENU {
            open_windows_shell_menu(pane_index, screen_pt);
        } else {
            dispatch_command(cmd);
        }
    }
}

fn drain_file_op_events() {
    loop {
        enum Step {
            Done {
                layout_changed: bool,
                main_hwnd: HWND,
                net_refreshes: Vec<PaneUiSync>,
            },
            ShowPrompt {
                owner: HWND,
                dpi: u32,
                pending: Arc<qx_core::file_op_queue::PendingPrompt>,
            },
        }

        let step = APP.with_borrow_mut(|slot| {
            let Some(app) = slot.as_mut() else {
                return Step::Done {
                    layout_changed: false,
                    main_hwnd: HWND::default(),
                    net_refreshes: Vec::new(),
                };
            };
            let mut layout_changed = false;
            let mut net_refreshes = Vec::new();

            while let Some(ev) = app.file_ops.try_recv() {
                let was_vis = app.file_op_banner.is_visible();
                match ev {
                    FileOpEvent::Started {
                        kind, queued_ops, ..
                    } => {
                        app.file_op_banner = FileOpBanner::Active {
                            kind,
                            current_item: Vec::new(),
                            items_done: 0,
                            items_total: 0,
                            bytes_done: 0,
                            bytes_total: 0,
                            queued_ops,
                            cancelling: false,
                        };
                    }
                    FileOpEvent::Progress(p) => {
                        let cancelling = matches!(
                            app.file_op_banner,
                            FileOpBanner::Active {
                                cancelling: true,
                                ..
                            }
                        );
                        app.file_op_banner = FileOpBanner::Active {
                            kind: p.kind,
                            current_item: p.current_item,
                            items_done: p.items_done,
                            items_total: p.items_total,
                            bytes_done: p.bytes_done,
                            bytes_total: p.bytes_total,
                            queued_ops: p.queued_ops,
                            cancelling,
                        };
                    }
                    FileOpEvent::Prompt(pending) => {
                        return Step::ShowPrompt {
                            owner: app.main_hwnd,
                            dpi: app.theme.dpi,
                            pending,
                        };
                    }
                    FileOpEvent::Completed(report) => {
                        app.file_op_completions = app.file_op_completions.saturating_add(1);
                        let op_ok = !report.cancelled
                            && report.succeeded > 0
                            && report.failed.is_empty()
                            && report.skipped.is_empty()
                            && report.partial_moves.is_empty();
                        app.last_file_op_ok = op_ok;
                        app.last_file_op_summary = if op_ok {
                            String::new()
                        } else {
                            format!(
                                "{:?}: succeeded={}, skipped={}, failed={}, partial_moves={}, cancelled={}",
                                report.kind,
                                report.succeeded,
                                report.skipped.len(),
                                report.failed.len(),
                                report.partial_moves.len(),
                                report.cancelled,
                            )
                        };
                        app.file_op_banner = banner_from_report(*report);
                        // Local panes update automatically via `Watcher`; refresh visible network
                        // panes because network folders skip watching (§2.4).
                        let visible = app.visible_panes.min(app.panes.len());
                        for idx in 0..visible {
                            if app.panes[idx].path().is_network()
                                && !app.panes[idx].loading
                                && !app.panes[idx].deferred_network
                                && let Some(s) = app.start_pane_background_refresh(idx)
                            {
                                net_refreshes.push(s);
                            }
                        }
                    }
                }
                if app.file_op_banner.is_visible() != was_vis {
                    layout_changed = true;
                }
            }

            Step::Done {
                layout_changed,
                main_hwnd: app.main_hwnd,
                net_refreshes,
            }
        });

        match step {
            Step::ShowPrompt {
                owner,
                dpi,
                pending,
            } => {
                #[cfg(test)]
                if let Some(answer) = tests::ANSWER_PROMPT.get() {
                    pending.reply(answer(&pending.prompt));
                    continue;
                }
                let reply = match &pending.prompt {
                    FileOpPrompt::Conflict {
                        src_name,
                        dst_path_display,
                        src_is_dir,
                        dst_is_dir,
                    } => PromptReply::Conflict(show_conflict_dialog(
                        owner,
                        dpi,
                        src_name,
                        dst_path_display,
                        *src_is_dir,
                        *dst_is_dir,
                    )),
                    FileOpPrompt::ReadOnly {
                        item_display,
                        is_delete,
                    } => PromptReply::ReadOnly(show_readonly_dialog(
                        owner,
                        dpi,
                        item_display,
                        *is_delete,
                    )),
                    FileOpPrompt::NonRecyclable { items } => {
                        PromptReply::NonRecyclable(show_non_recyclable_dialog(owner, dpi, items))
                    }
                };
                pending.reply(reply);
            }
            Step::Done {
                layout_changed,
                main_hwnd,
                net_refreshes,
            } => {
                if layout_changed {
                    reposition_panes();
                } else if !main_hwnd.is_invalid() {
                    invalidate_rect(main_hwnd, None);
                }
                for s in net_refreshes {
                    s.apply();
                }
                #[cfg(feature = "soak")]
                wake_soak_if_active();
                break;
            }
        }
    }
}

fn handle_banner_click(hit: BannerHit) {
    match hit {
        BannerHit::None => {}
        BannerHit::Cancel => {
            let main_hwnd = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                app.file_ops.cancel_current();
                if let FileOpBanner::Active { cancelling, .. } = &mut app.file_op_banner {
                    *cancelling = true;
                }
                Some(app.main_hwnd)
            });
            if let Some(h) = main_hwnd {
                invalidate_rect(h, None);
            }
        }
        BannerHit::RemoveCopies => {
            let records = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                if let FileOpBanner::Summary {
                    unmoved_created_copies,
                    ..
                } = &mut app.file_op_banner
                {
                    Some(std::mem::take(unmoved_created_copies))
                } else {
                    None
                }
            });
            if let Some(records) = records
                && !records.is_empty()
            {
                // Run unmoved-copy cleanup off the UI thread via `FileOpQueue`.
                submit_file_op(FileOpRequest::CleanupUnmovedCopies { records });
            }
        }
        BannerHit::Dismiss => {
            let changed = APP.with_borrow_mut(|slot| {
                let Some(app) = slot.as_mut() else {
                    return false;
                };
                let was = app.file_op_banner.is_visible();
                app.file_op_banner = FileOpBanner::Hidden;
                was
            });
            if changed {
                reposition_panes();
            }
        }
    }
}

fn clear_all_drop_highlights(app: &mut App) -> Vec<HWND> {
    let mut dirty = Vec::new();
    for p in &mut app.panes {
        if p.set_drop_highlight(None) {
            dirty.push(p.hwnd());
        }
    }
    dirty
}

fn cancel_internal_drag() {
    let (gesture_id, dirty) = APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return (None, Vec::new());
        };
        let drag = app.drag.take();
        if let Some(ref d) = drag
            && let Some(cid) = d.capture_id
        {
            app.cancel_pending_capture(cid);
        }
        let dirty = clear_all_drop_highlights(app);
        (drag.map(|d| d.gesture_id), dirty)
    });
    if let Some(id) = gesture_id {
        release_gesture_capture(Some(id));
        for h in dirty {
            invalidate_rect(h, None);
        }
    }
}

fn update_internal_drag(screen_pt: POINT) {
    let (dx_min, dy_min) = drag_threshold();
    let ctrl_down = is_key_down(VK_CONTROL.0);
    let shift_down = is_key_down(VK_SHIFT.0);

    let dirty = APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return Vec::new();
        };
        let Some(mut drag) = app.drag.take() else {
            return Vec::new();
        };

        if !drag.active {
            let dx = (screen_pt.x - drag.start_screen.x).abs();
            let dy = (screen_pt.y - drag.start_screen.y).abs();
            if dx < dx_min && dy < dy_min {
                app.drag = Some(drag);
                return Vec::new();
            }
            drag.active = true;
            if drag.capture_id.is_none() && drag.expected_identities.is_none() {
                drag.capture_id = app.enqueue_identity_capture(
                    drag.src_pane_id,
                    drag.src_path.clone(),
                    drag.src_local_dir.clone(),
                    drag.items.clone(),
                    CaptureStore::InternalDrag,
                );
            }
        }

        let main_pt = screen_to_client(app.main_hwnd, screen_pt);
        let geom = app
            .layout
            .compute(app.client_w, app.pane_area_height(), app.theme.splitter_px);
        let visible = app.visible_panes.min(app.panes.len());
        let hit_pane = geom
            .panes
            .iter()
            .take(visible)
            .position(|r| r.contains(main_pt.x, main_pt.y));

        let mut new_target_pane = None;
        let mut new_target_row = None;
        let mut new_target_dir = None;

        if let Some(t_idx) = hit_pane {
            let pane_pt = screen_to_client(app.panes[t_idx].hwnd(), screen_pt);
            let hovered_folder = app.panes[t_idx]
                .hit_test_row(pane_pt.y, &app.theme)
                .and_then(|row| {
                    let sub = app.panes[t_idx].subfolder_path_for_row(row)?;
                    // Never drop a dragged folder onto itself in the same pane.
                    if t_idx == drag.src_pane_idx
                        && let Some(entry_idx) = app.panes[t_idx].view().entry_index(row)
                        && let Some(entry) = app.panes[t_idx].listing().get(entry_idx)
                    {
                        let name = app.panes[t_idx].listing().name_utf16(entry);
                        if drag.items.iter().any(|i| i.as_slice() == name) {
                            return None;
                        }
                    }
                    Some((row, sub))
                });

            if let Some((row, sub)) = hovered_folder {
                new_target_pane = Some(t_idx);
                new_target_row = Some(row);
                new_target_dir = Some(sub);
            } else if t_idx != drag.src_pane_idx {
                new_target_pane = Some(t_idx);
                new_target_dir = Some(app.panes[t_idx].path().clone());
            }
        }

        drag.target_pane_idx = new_target_pane;
        drag.target_folder_row = new_target_row;
        drag.is_copy = if ctrl_down {
            true
        } else if shift_down {
            false
        } else if let Some(ref dst) = new_target_dir {
            // Same local drive -> Move; different drive or network -> Copy.
            match (drag.src_path.drive_root_cstr(), dst.drive_root_cstr()) {
                (Some(a), Some(b)) => !qx_win::text::equals_ignore_case(
                    a.as_slice_without_nul(),
                    b.as_slice_without_nul(),
                ),
                _ => true,
            }
        } else {
            false
        };
        drag.target_dir = new_target_dir;

        let mut dirty = Vec::new();
        for (idx, p) in app.panes.iter_mut().enumerate() {
            let hl = if drag.target_pane_idx == Some(idx) {
                Some(drag.target_folder_row)
            } else {
                None
            };
            if p.set_drop_highlight(hl) {
                dirty.push(p.hwnd());
            }
        }
        app.drag = Some(drag);
        dirty
    });

    for h in dirty {
        invalidate_rect(h, None);
    }
}

fn finish_internal_drag() {
    let outcome = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        let drag = app.drag.take()?;
        let gesture_id = drag.gesture_id;
        let mut dirty = clear_all_drop_highlights(app);
        let mut sync = None;

        if drag.active {
            if let Some(dst) = drag.target_dir
                && dst != drag.src_path
                && !drag.items.is_empty()
            {
                let items: Vec<(WidePath, Vec<u16>)> = drag
                    .items
                    .into_iter()
                    .map(|n| (drag.src_path.clone(), n))
                    .collect();
                let op_req = if drag.is_copy {
                    FileOpRequest::Copy {
                        items,
                        dst_dir: dst,
                    }
                } else {
                    FileOpRequest::Move {
                        items,
                        dst_dir: dst,
                    }
                };
                let need = match (drag.expected_identities, drag.capture_id) {
                    (Some(ids), _) => Need::Ready(ids),
                    (None, Some(cid)) => Need::Capture(cid),
                    // Capture refused (backlog full): items are skipped and reported.
                    (None, None) => Need::Ready(Vec::new()),
                };
                #[cfg(test)]
                tests::DROPS_COMMITTED.set(tests::DROPS_COMMITTED.get() + 1);
                app.issue(
                    IssuedAction::Submit {
                        request: op_req,
                        require_identities: true,
                    },
                    need,
                );
            } else if let Some(cid) = drag.capture_id {
                app.cancel_pending_capture(cid);
            }
        } else {
            if let Some(cid) = drag.capture_id {
                app.cancel_pending_capture(cid);
            }
            if drag.preserve_multi_until_up
                && let Some(pane) = app.panes.get_mut(drag.src_pane_idx)
            {
                sync = pane.select_row(Some(drag.clicked_row), &app.theme);
                dirty.push(pane.hwnd());
            }
        }
        Some((gesture_id, dirty, sync))
    });

    if let Some((gesture_id, dirty, sync)) = outcome {
        release_gesture_capture(Some(gesture_id));
        if let Some(s) = sync {
            s.apply();
        }
        for h in dirty {
            invalidate_rect(h, None);
        }
        pump_issued_ops();
    }
}

fn snapshot_session_panes(app: &App) -> Vec<SessionPane> {
    let mut panes = Vec::with_capacity(4);
    for pane in &app.panes {
        let tabs: Vec<SessionTab> = pane
            .tabs
            .tabs()
            .iter()
            .map(|t| SessionTab {
                path: t.path.clone(),
                sort: t.view.spec(),
            })
            .collect();
        panes.push(SessionPane {
            tabs,
            active_tab: pane.tabs.active_index(),
            columns: pane.column_widths.clamped(),
        });
    }
    for p in app
        .deferred_session_panes
        .iter()
        .skip(panes.len())
        .flatten()
    {
        panes.push(p.clone());
    }
    panes
}

fn snapshot_session(app: &App, hwnd: HWND) -> SessionState {
    let window = get_window_placement_info(hwnd).map(|wp| WindowBounds {
        left: wp.left,
        top: wp.top,
        width: wp.width,
        height: wp.height,
        maximized: wp.maximized,
    });
    let panes = snapshot_session_panes(app);
    SessionState {
        layout: app.layout.mode,
        split_x: app.layout.split_x,
        split_y: app.layout.split_y,
        active_pane: app.active_pane.min(panes.len().saturating_sub(1)),
        window,
        panes,
    }
}

fn rebuild_menu_bar() {
    let plan = APP.with_borrow(|slot| {
        let app = slot.as_ref()?;
        Some((
            app.main_hwnd,
            app.layout.mode,
            app.settings.folder_sets.clone(),
        ))
    });
    let Some((main_hwnd, mode, folder_sets)) = plan else {
        return;
    };
    let Ok(new_menu) = build_menu_bar(mode, &folder_sets) else {
        return;
    };
    // `SetMenu`/`DrawMenuBar` send messages to our windows: swap with `APP` released.
    let mut menu_bar = APP.with_borrow_mut(|slot| slot.as_mut().and_then(|a| a.menu_bar.take()));
    if let Err(e) = replace_window_menu(main_hwnd, &mut menu_bar, new_menu) {
        log::warn!("failed to refresh menu bar: {e}");
    }
    let leftover = APP.with_borrow_mut(|slot| match slot.as_mut() {
        Some(app) => std::mem::replace(&mut app.menu_bar, menu_bar),
        None => menu_bar,
    });
    drop(leftover);
}

fn save_current_folder_set_dialog() {
    let info = APP.with_borrow(|slot| {
        let app = slot.as_ref()?;
        let suggested = format!("Set {}", app.settings.folder_sets.len() + 1);
        Some((app.main_hwnd, app.theme.dpi, suggested))
    });
    let Some((owner, dpi, suggested)) = info else {
        return;
    };
    if let Some(name) = show_save_folder_set_dialog(owner, dpi, &suggested) {
        let _ = save_current_folder_set(&name);
    }
}

fn drain_config_events() {
    loop {
        let ev = APP.with_borrow_mut(|slot| slot.as_mut()?.config_worker.as_mut()?.try_recv());
        let Some(ev) = ev else {
            break;
        };
        match ev {
            ConfigEvent::StartupLoaded(res) => {
                let late_session = APP.with_borrow_mut(|slot| {
                    let app = slot.as_mut()?;
                    app.config_paths = Some(res.paths);
                    app.settings = res.settings.value;
                    app.settings_write_protected = res.settings.write_protected;
                    app.settings_loaded = true;
                    app.evict_hidden_tabs();

                    #[cfg(feature = "soak")]
                    let is_soak = app.soak.is_some();
                    #[cfg(not(feature = "soak"))]
                    let is_soak = false;

                    let mut to_restore: Option<SessionState> = None;
                    if let Some(sess_out) = res.session {
                        app.session_write_protected = sess_out.write_protected;
                        app.saved_session_exists = sess_out.existed;
                        if !app.cli_override
                            && !is_soak
                            && app.settings.restore_session
                            && !app.user_interacted
                            && sess_out.existed
                            && !sess_out.value.panes.is_empty()
                        {
                            to_restore = Some(sess_out.value);
                        }
                    }
                    // Keep `config_pending = true` until `apply_restored_session_late` installs
                    // the restored panes/paths so B1 `first_frame` never fires on the placeholder.
                    if to_restore.is_none() {
                        app.config_pending = false;
                    }
                    Some(to_restore)
                });
                rebuild_menu_bar();
                if let Some(Some(sess)) = late_session {
                    apply_restored_session_late(sess);
                    let pane0 = APP.with_borrow_mut(|slot| {
                        let app = slot.as_mut()?;
                        app.session_baseline = app.session_toml();
                        app.config_pending = false;
                        app.panes.first().map(Pane::hwnd)
                    });
                    if let Some(h) = pane0 {
                        invalidate_rect(h, None);
                    }
                }
            }
            ConfigEvent::SettingsSaved(ev) => {
                let qx_core::config_worker::SettingsSaveEvent {
                    paths,
                    settings_loaded,
                    write_protected,
                    reloaded_settings,
                    result,
                } = *ev;
                match result {
                    Ok(saved_settings) => {
                        APP.with_borrow_mut(|slot| {
                            if let Some(app) = slot.as_mut() {
                                if let Some(p) = paths {
                                    app.config_paths = Some(p);
                                }
                                if settings_loaded {
                                    app.settings_loaded = true;
                                }
                                if let Some(wp) = write_protected {
                                    app.settings_write_protected = wp;
                                }
                                app.settings_save_in_flight = false;
                                app.settings = saved_settings;
                            }
                        });
                        rebuild_menu_bar();
                    }
                    Err(e) => {
                        let mut should_rebuild_menu = false;
                        APP.with_borrow_mut(|slot| {
                            if let Some(app) = slot.as_mut() {
                                if let Some(p) = paths {
                                    app.config_paths = Some(p);
                                }
                                if settings_loaded {
                                    app.settings_loaded = true;
                                }
                                if let Some(wp) = write_protected {
                                    app.settings_write_protected = wp;
                                }
                                if let Some(reloaded) = reloaded_settings {
                                    app.settings = reloaded;
                                    should_rebuild_menu = true;
                                }
                                app.settings_save_in_flight = false;
                            }
                        });
                        if should_rebuild_menu {
                            rebuild_menu_bar();
                        }
                        show_warning_banner(&format!("Could not save settings.toml: {e}"));
                    }
                }
            }
        }
    }
}

/// Applies a session loaded asynchronously off the startup thread when the user has not yet
/// interacted with the window.
fn apply_restored_session_late(sess: SessionState) {
    close_all_inline_renames();
    cancel_internal_drag();
    switch_layout_internal(sess.layout, false);

    let (syncs, main_hwnd, window_bounds, show_window, dropped_placeholders) =
        APP.with_borrow_mut(|slot| {
            let Some(app) = slot.as_mut() else {
                return (Vec::new(), None, None, false, Vec::new());
            };
            app.layout.split_x = sess.split_x.clamp(0.15, 0.85);
            app.layout.split_y = sess.split_y.clamp(0.15, 0.85);

            let default_dir = WidePath::default_start_dir();
            app.saved_paths.clear();
            for sp in &sess.panes {
                if let Some(t) = sp.tabs.get(sp.active_tab).or_else(|| sp.tabs.first()) {
                    app.saved_paths.push(t.path.clone());
                }
            }
            while app.saved_paths.len() < 4 {
                app.saved_paths.push(default_dir.clone());
            }

            let visible = app.visible_panes.min(app.panes.len());
            // Discard any unused default placeholder panes beyond the restored visible layout so
            // their child HWNDs are released and `snapshot_session` never persists phantom panes.
            let dropped_placeholders = if app.panes.len() > visible {
                app.panes.split_off(visible)
            } else {
                Vec::new()
            };
            app.deferred_session_panes = vec![None; 4];
            let mut syncs = Vec::new();
            for (pane_idx, sp) in sess.panes.into_iter().take(4).enumerate() {
                if pane_idx >= visible {
                    app.deferred_session_panes[pane_idx] = Some(sp);
                    continue;
                }
                if sp.tabs.is_empty() {
                    continue;
                }
                let mut tabs_vec = Vec::with_capacity(sp.tabs.len());
                for st in sp.tabs {
                    let mut tab = app.next_tab(st.path);
                    tab.view = View::with_spec(st.sort);
                    tabs_vec.push(tab);
                }
                let Some(pane_tabs) = PaneTabs::from_tabs(tabs_vec, sp.active_tab) else {
                    continue;
                };
                let active_path = pane_tabs.active_tab().path.clone();
                let pane_id = app.panes[pane_idx].id;
                // Advance generation & delta_seq and clear watch/pending-delta state BEFORE
                // installing restored tabs so queued placeholder completions or watch events
                // can never populate a restored tab or trigger I/O on a deferred UNC path.
                app.panes[pane_idx].reset_for_tab_replace();
                app.io_pool.cancel_pane(pane_id);
                app.panes[pane_idx].tabs = pane_tabs;
                app.panes[pane_idx].column_widths = sp.columns.clamped();
                if active_path.is_network() {
                    // §2.5: never touch the network automatically on restore; load lazily on demand.
                    app.panes[pane_idx].deferred_network = true;
                    app.panes[pane_idx].loading = false;
                    let sync = PaneUiSync {
                        scroll: Some(app.panes[pane_idx].scroll_sync(&app.theme)),
                        address_rect: None,
                        address_text: app.panes[pane_idx].address_text_sync(),
                        invalidate: Some(app.panes[pane_idx].hwnd()),
                    };
                    syncs.push(sync);
                } else if let Some(s) = app.start_pane_navigate(pane_idx, active_path, false) {
                    syncs.push(s);
                }
            }
            let next_active = sess.active_pane.min(visible.saturating_sub(1));
            app.active_pane = next_active;
            for (i, p) in app.panes.iter_mut().enumerate() {
                p.active = i == next_active;
            }
            app.evict_hidden_tabs();
            (
                syncs,
                Some(app.main_hwnd),
                sess.window,
                app.show_window,
                dropped_placeholders,
            )
        });
    // Drop discarded placeholder panes outside `APP` borrow (DestroyWindow is re-entrant).
    drop(dropped_placeholders);

    if let (Some(h), Some(wb)) = (main_hwnd, window_bounds) {
        let (l, t, w, h_px) = clamp_window_rect_to_monitor(wb.left, wb.top, wb.width, wb.height);
        set_window_bounds(
            h,
            RECT {
                left: l,
                top: t,
                right: l + w,
                bottom: t + h_px,
            },
        );
        if wb.maximized && show_window {
            qx_win::user::show_window_maximized(h);
        }
    }
    reposition_panes();
    for s in syncs {
        s.apply();
    }
    if let Some(h) = main_hwnd {
        invalidate_rect(h, None);
    }
}

fn save_current_folder_set(name: &str) -> bool {
    let plan = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        if app.config_pending {
            return Some(Err(
                "Settings are still loading; try again once settings.toml finishes loading."
                    .to_string(),
            ));
        }
        if app.settings_save_in_flight {
            return Some(Err(
                "A settings save is already in progress; try again shortly.".to_string(),
            ));
        }
        if app.settings_write_protected {
            return Some(Err(
                "settings.toml has errors and is write-protected; fix or remove it before saving folder sets."
                    .to_string(),
            ));
        }
        let visible = app.visible_panes.min(app.panes.len());
        let panes: Vec<FolderSetPane> = app.panes[..visible]
            .iter()
            .map(|p| FolderSetPane {
                tabs: p.tabs.tabs().iter().map(|t| t.path.clone()).collect(),
                active_tab: p.tabs.active_index(),
            })
            .collect();
        let set = FolderSet {
            name: name.to_string(),
            layout: app.layout.mode,
            split_x: app.layout.split_x,
            split_y: app.layout.split_y,
            panes,
        };
        if !is_valid_folder_set_name(&set.name) || set.panes.is_empty() {
            return Some(Err(
                "Could not save folder set (invalid name or empty panes).".to_string(),
            ));
        }

        let persistent = app.config_paths.is_some() || app.resolve_default_config;
        if persistent && !app.settings_loaded {
            // Never overwrite an unloaded settings.toml with defaults: first retry reading the
            // real file on the config worker, then apply this edit on top of it (or refuse if the
            // read fails or encounters a newer schema).
            let override_paths = app.config_paths.clone();
            if let Some(worker) = app.config_worker.as_mut() {
                match worker
                    .submit_reload_and_edit_settings(override_paths, SettingsEdit::UpsertFolderSet(set))
                {
                    Ok(()) => {
                        app.settings_save_in_flight = true;
                        return Some(Ok(false));
                    }
                    Err(e) => {
                        return Some(Err(format!("Could not load/save settings.toml: {e}")));
                    }
                }
            }
            return Some(Err("Settings worker unavailable.".to_string()));
        }

        // Transactional: mutate ONLY a candidate copy; publish to live settings + menu ONLY after
        // off-UI-thread atomic save succeeds.
        let mut candidate = app.settings.clone();
        if !candidate.upsert_folder_set(set) {
            return Some(Err(
                "Could not save folder set (invalid name or limit reached).".to_string(),
            ));
        }
        let persistent_target: Option<Option<std::path::PathBuf>> =
            if let Some(ref paths) = app.config_paths {
                Some(Some(paths.settings_path.clone()))
            } else if app.resolve_default_config {
                Some(None)
            } else {
                None
            };
        if let Some(save_path) = persistent_target {
            if let Some(worker) = app.config_worker.as_mut() {
                match worker.submit_save_settings(save_path, candidate) {
                    Ok(()) => {
                        app.settings_save_in_flight = true;
                        return Some(Ok(false));
                    }
                    Err(e) => {
                        return Some(Err(format!("Could not save settings.toml: {e}")));
                    }
                }
            }
            return Some(Err("Settings worker unavailable.".to_string()));
        }
        app.settings = candidate;
        Some(Ok(true))
    });
    match plan {
        Some(Ok(published_immediately)) => {
            if published_immediately {
                rebuild_menu_bar();
            }
            true
        }
        Some(Err(msg)) => {
            show_warning_banner(&msg);
            false
        }
        None => false,
    }
}

fn load_folder_set_by_index(idx: usize) -> bool {
    #[cfg(test)]
    tests::FOLDER_SET_LOADS.set(tests::FOLDER_SET_LOADS.get() + 1);
    let Some(set) = APP.with_borrow(|slot| slot.as_ref()?.settings.folder_sets.get(idx).cloned())
    else {
        return false;
    };
    close_all_inline_renames();
    cancel_internal_drag();
    switch_layout(set.layout);

    let (syncs, main_hwnd) = APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return (Vec::new(), None);
        };
        app.user_interacted = true;
        app.layout.split_x = set.split_x.clamp(0.15, 0.85);
        app.layout.split_y = set.split_y.clamp(0.15, 0.85);

        let visible = app.visible_panes.min(app.panes.len());
        let mut syncs = Vec::new();
        for pane_idx in 0..visible {
            let Some(fp) = set.panes.get(pane_idx) else {
                continue;
            };
            if fp.tabs.is_empty() {
                continue;
            }
            let tabs_vec: Vec<Tab> = fp.tabs.iter().map(|p| app.next_tab(p.clone())).collect();
            let Some(pane_tabs) = PaneTabs::from_tabs(tabs_vec, fp.active_tab) else {
                continue;
            };
            let active_path = pane_tabs.active_tab().path.clone();
            let pane_id = app.panes[pane_idx].id;
            app.panes[pane_idx].reset_for_tab_replace();
            app.io_pool.cancel_pane(pane_id);
            app.panes[pane_idx].tabs = pane_tabs;
            if let Some(s) = app.start_pane_navigate(pane_idx, active_path, false) {
                syncs.push(s);
            }
        }
        app.evict_hidden_tabs();
        (syncs, Some(app.main_hwnd))
    });

    reposition_panes();
    for s in syncs {
        s.apply();
    }
    if let Some(h) = main_hwnd {
        invalidate_rect(h, None);
    }
    true
}

fn delete_folder_set_by_index(idx: usize) -> bool {
    let plan = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        if app.config_pending {
            return Some(Err(
                "Settings are still loading; try again once settings.toml finishes loading."
                    .to_string(),
            ));
        }
        if app.settings_save_in_flight {
            return Some(Err(
                "A settings save is already in progress; try again shortly.".to_string(),
            ));
        }
        if app.settings_write_protected {
            return Some(Err(
                "settings.toml has errors and is write-protected; fix or remove it before editing folder sets."
                    .to_string(),
            ));
        }
        let persistent = app.config_paths.is_some() || app.resolve_default_config;
        if persistent && !app.settings_loaded {
            let override_paths = app.config_paths.clone();
            if let Some(worker) = app.config_worker.as_mut() {
                match worker.submit_reload_and_edit_settings(
                    override_paths,
                    SettingsEdit::DeleteFolderSetByIndex(idx),
                ) {
                    Ok(()) => {
                        app.settings_save_in_flight = true;
                        return Some(Ok(false));
                    }
                    Err(e) => {
                        return Some(Err(format!("Could not load/save settings.toml: {e}")));
                    }
                }
            }
            return Some(Err("Settings worker unavailable.".to_string()));
        }
        if idx >= app.settings.folder_sets.len() {
            return None;
        }
        // Transactional: remove from a candidate copy ONLY; publish after save succeeds.
        let mut candidate = app.settings.clone();
        candidate.folder_sets.remove(idx);
        let persistent_target: Option<Option<std::path::PathBuf>> =
            if let Some(ref paths) = app.config_paths {
                Some(Some(paths.settings_path.clone()))
            } else if app.resolve_default_config {
                Some(None)
            } else {
                None
            };
        if let Some(save_path) = persistent_target {
            if let Some(worker) = app.config_worker.as_mut() {
                match worker.submit_save_settings(save_path, candidate) {
                    Ok(()) => {
                        app.settings_save_in_flight = true;
                        return Some(Ok(false));
                    }
                    Err(e) => {
                        return Some(Err(format!("Could not save settings.toml: {e}")));
                    }
                }
            }
            return Some(Err("Settings worker unavailable.".to_string()));
        }
        app.settings = candidate;
        Some(Ok(true))
    });
    match plan {
        Some(Ok(published_immediately)) => {
            if published_immediately {
                rebuild_menu_bar();
            }
            true
        }
        Some(Err(msg)) => {
            show_warning_banner(&msg);
            false
        }
        None => false,
    }
}

fn dispatch_command(cmd: usize) {
    let changes_session = !matches!(
        cmd,
        CMD_EXIT | CMD_FOLDER_SET_SAVE | CMD_FOLDER_SET_DELETE_BASE..=6264
    );
    let active = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        if changes_session {
            app.user_interacted = true;
        }
        Some(app.active_pane)
    });
    let Some(active_idx) = active else {
        return;
    };
    match cmd {
        CMD_EXIT => {
            let main = APP.with_borrow(|slot| slot.as_ref().map(|a| a.main_hwnd));
            if let Some(m) = main {
                post_message(m, WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        CMD_LAYOUT_1 => switch_layout(LayoutMode::Single),
        CMD_LAYOUT_2H => switch_layout(LayoutMode::TwoSideBySide),
        CMD_LAYOUT_2V => switch_layout(LayoutMode::TwoStacked),
        CMD_LAYOUT_3 => switch_layout(LayoutMode::Three),
        CMD_LAYOUT_4 => switch_layout(LayoutMode::Four),
        CMD_TAB_NEW => open_tab_in_pane(active_idx, None),
        CMD_TAB_CLOSE => close_tab_in_pane(active_idx, {
            APP.with_borrow(|slot| {
                slot.as_ref()
                    .and_then(|a| a.panes.get(active_idx))
                    .map_or(0, |p| p.tabs.active_index())
            })
        }),
        CMD_TAB_NEXT => cycle_tab_in_pane(active_idx, true),
        CMD_TAB_PREV => cycle_tab_in_pane(active_idx, false),
        CMD_TAB_REOPEN => reopen_closed_tab(active_idx),
        CMD_NAV_BACK => go_back(active_idx),
        CMD_NAV_FORWARD => go_forward(active_idx),
        CMD_NAV_UP => go_up(active_idx),
        CMD_NAV_REFRESH => refresh_pane(active_idx),
        CMD_FOCUS_ADDRESS => focus_address_bar(active_idx),
        CMD_NEXT_PANE => cycle_active_pane(true),
        CMD_PREV_PANE => cycle_active_pane(false),
        CMD_SORT_NAME => sort_pane(active_idx, SortColumn::Name),
        CMD_SORT_SIZE => sort_pane(active_idx, SortColumn::Size),
        CMD_SORT_MODIFIED => sort_pane(active_idx, SortColumn::Modified),
        CMD_SORT_TYPE => sort_pane(active_idx, SortColumn::Type),
        CMD_FILE_COPY => copy_or_cut_selected(active_idx, false),
        CMD_FILE_CUT => copy_or_cut_selected(active_idx, true),
        CMD_FILE_PASTE => paste_into_pane(active_idx),
        CMD_FILE_COPY_OTHER_PANE => transfer_to_other_pane(active_idx, false),
        CMD_FILE_MOVE_OTHER_PANE => transfer_to_other_pane(active_idx, true),
        CMD_FILE_RENAME => start_inline_rename(active_idx),
        CMD_FILE_NEW_FOLDER => trigger_new_folder(active_idx),
        CMD_FILE_DELETE_RECYCLE => delete_selected(active_idx, false),
        CMD_FILE_DELETE_PERM => delete_selected(active_idx, true),
        CMD_SELECT_ALL => select_all_in_pane(active_idx),
        CMD_OPEN_ITEM => open_selected_item(active_idx),
        CMD_FOLDER_SET_SAVE => save_current_folder_set_dialog(),
        c if (CMD_FOLDER_SET_LOAD_BASE..CMD_FOLDER_SET_LOAD_BASE + MAX_FOLDER_SETS)
            .contains(&c) =>
        {
            let _ = load_folder_set_by_index(c - CMD_FOLDER_SET_LOAD_BASE);
        }
        c if (CMD_FOLDER_SET_DELETE_BASE..CMD_FOLDER_SET_DELETE_BASE + MAX_FOLDER_SETS)
            .contains(&c) =>
        {
            let _ = delete_folder_set_by_index(c - CMD_FOLDER_SET_DELETE_BASE);
        }
        _ => {}
    }
}

extern "system" fn address_edit_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if let Some(r) = handle_while_busy(WndKind::Edit, hwnd, msg, wp, lp) {
        return r;
    }
    let pane_id = get_window_user_data(hwnd) as usize;
    let orig = APP.with_borrow(|slot| {
        slot.as_ref()
            .and_then(|a| a.panes.iter().find(|p| p.id == pane_id))
            .and_then(|p| p.orig_edit_proc)
    });

    match msg {
        WM_SETFOCUS => {
            let idx = APP.with_borrow(|slot| {
                slot.as_ref()
                    .and_then(|a| a.panes.iter().position(|p| p.id == pane_id))
            });
            if let Some(i) = idx {
                activate_pane(i, false);
            }
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wp.0 as u16;
            let is_sys = msg == WM_SYSKEYDOWN;
            if let Some(cmd) = match_global_shortcut(vk, is_sys, true) {
                dispatch_command(cmd);
                return LRESULT(0);
            }
            if !is_sys && vk == VK_RETURN.0 {
                let text = get_window_text_utf16(hwnd);
                submit_address_bar_for_pane_id(pane_id, &text);
                return LRESULT(0);
            }
            if !is_sys && vk == VK_ESCAPE.0 {
                let target = APP.with_borrow(|slot| {
                    let app = slot.as_ref()?;
                    let idx = app.panes.iter().position(|p| p.id == pane_id)?;
                    Some((idx, app.panes[idx].hwnd()))
                });
                if let Some((idx, pane_hwnd)) = target {
                    restore_address_bar_text(idx);
                    set_focus(pane_hwnd);
                }
                return LRESULT(0);
            }
            if !is_sys && vk == VK_TAB.0 && !is_key_down(VK_CONTROL.0) {
                let pane_hwnd = APP.with_borrow(|slot| {
                    slot.as_ref()?
                        .panes
                        .iter()
                        .find(|p| p.id == pane_id)
                        .map(Pane::hwnd)
                });
                if let Some(h) = pane_hwnd {
                    set_focus(h);
                }
                return LRESULT(0);
            }
        }
        WM_CHAR => {
            let ch = wp.0 as u16;
            // Swallow CR, ESC, Tab, and our global Ctrl+T/W/L control chars so EDIT doesn't beep.
            if matches!(ch, 0x09 | 0x0C | 0x0D | 0x14 | 0x17 | 0x1B) {
                return LRESULT(0);
            }
        }
        _ => {}
    }

    let gesture = edit_gesture_start(msg);
    // SAFETY: `orig` is the original EDIT `WNDPROC` saved by `subclass_window`.
    let r = if orig.is_some() {
        unsafe { call_window_proc(orig, hwnd, msg, wp, lp) }
    } else {
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    };
    if let Some(g) = gesture {
        settle_gesture_capture(hwnd, g);
    }
    r
}

extern "system" fn main_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if let Some(r) = handle_while_busy(WndKind::Main, hwnd, msg, wp, lp) {
        return r;
    }
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_CLOSE => {
            close_main_window(hwnd);
            LRESULT(0)
        }
        WM_APP_DRAIN => {
            run_deferred(hwnd);
            LRESULT(0)
        }
        WM_SETFOCUS => {
            let target = APP.with_borrow(|slot| {
                let app = slot.as_ref()?;
                Some(app.panes.get(app.active_pane)?.hwnd())
            });
            if let Some(h) = target {
                set_focus(h);
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let state = (wp.0 & 0xFFFF) as u32;
            if state != WA_INACTIVE {
                refresh_active_network_pane();
            }
            // SAFETY: Standard default activation handling.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_SIZE => {
            close_all_inline_renames();
            let w = (lp.0 & 0xFFFF) as i16 as i32;
            let h = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
            APP.with_borrow_mut(|slot| {
                if let Some(app) = slot.as_mut() {
                    app.client_w = w.max(0);
                    app.client_h = h.max(0);
                }
            });
            reposition_panes();
            LRESULT(0)
        }
        WM_PAINT => {
            // `BeginPaint` may send `WM_NCPAINT`/`WM_ERASEBKGND`: begin it before borrowing `APP`.
            let Ok(paint_dc) = PaintDc::begin(hwnd) else {
                return LRESULT(0);
            };
            APP.with_borrow(|slot| {
                let Some(app) = slot.as_ref() else {
                    return;
                };
                let full = RECT {
                    left: 0,
                    top: 0,
                    right: app.client_w,
                    bottom: app.client_h,
                };
                paint_dc.fill_rect(full, &app.theme.splitter_brush);

                if let Some(active_axis) =
                    app.dragging_splitter.map(|(a, _)| a).or(app.hover_splitter)
                {
                    let geom = app.layout.compute(
                        app.client_w,
                        app.pane_area_height(),
                        app.theme.splitter_px,
                    );
                    for s in &geom.splitters {
                        let highlighted =
                            active_axis == SplitterAxis::Both || s.axis == active_axis;
                        if highlighted {
                            paint_dc
                                .fill_rect(to_win_rect(s.rect), &app.theme.splitter_active_brush);
                        }
                    }
                }

                paint_banner(
                    &paint_dc,
                    &app.file_op_banner,
                    app.client_w,
                    app.client_h,
                    &app.theme,
                );
            });
            end_paint(paint_dc);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let hit_code = (lp.0 & 0xFFFF) as u32;
            if hit_code == HTCLIENT {
                let cursor = APP.with_borrow(|slot| {
                    let app = slot.as_ref()?;
                    let axis = app
                        .dragging_splitter
                        .map(|(a, _)| a)
                        .or(app.hover_splitter)?;
                    Some(match axis {
                        SplitterAxis::Vertical => app.cursor_we,
                        SplitterAxis::Horizontal => app.cursor_ns,
                        SplitterAxis::Both => app.cursor_all,
                    })
                });
                if let Some(c) = cursor {
                    c.activate();
                    return LRESULT(1);
                }
            }
            // SAFETY: Standard fallback to default window procedure.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_MOUSEMOVE => {
            if take_pending_gesture_cancel() {
                return LRESULT(0);
            }
            let pt = lparam_point(lp);
            let (dragged, hover_changed) = APP.with_borrow_mut(|slot| {
                let Some(app) = slot.as_mut() else {
                    return (false, false);
                };
                if let Some((axis, _)) = app.dragging_splitter {
                    app.user_interacted = true;
                    app.layout.drag_splitter(
                        axis,
                        pt.x,
                        pt.y,
                        app.client_w,
                        app.pane_area_height(),
                        app.theme.splitter_px,
                    );
                    return (true, false);
                }
                let hit = app.layout.hit_test_splitter(
                    pt.x,
                    pt.y,
                    app.client_w,
                    app.pane_area_height(),
                    app.theme.splitter_px,
                );
                let changed = app.hover_splitter != hit;
                app.hover_splitter = hit;
                (false, changed)
            });
            if dragged {
                reposition_panes();
            } else if hover_changed {
                invalidate_rect(hwnd, None);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let pt = lparam_point(lp);
            let banner_hit = APP.with_borrow(|slot| {
                let app = slot.as_ref()?;
                Some(hit_test_banner(
                    &app.file_op_banner,
                    app.client_w,
                    app.client_h,
                    &app.theme,
                    pt.x,
                    pt.y,
                ))
            });
            if let Some(hit) = banner_hit
                && hit != BannerHit::None
            {
                handle_banner_click(hit);
                return LRESULT(0);
            }
            let gesture = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                let axis = app.layout.hit_test_splitter(
                    pt.x,
                    pt.y,
                    app.client_w,
                    app.pane_area_height(),
                    app.theme.splitter_px,
                )?;
                app.user_interacted = true;
                let id = start_gesture();
                app.dragging_splitter = Some((axis, id));
                Some(id)
            });
            if let Some(id) = gesture {
                begin_gesture_capture(hwnd, id);
                invalidate_rect(hwnd, None);
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let pt = lparam_point(lp);
            let reset = APP.with_borrow_mut(|slot| {
                let Some(app) = slot.as_mut() else {
                    return false;
                };
                if let Some(axis) = app.layout.hit_test_splitter(
                    pt.x,
                    pt.y,
                    app.client_w,
                    app.pane_area_height(),
                    app.theme.splitter_px,
                ) {
                    app.user_interacted = true;
                    app.layout.reset_splitter(axis);
                    true
                } else {
                    false
                }
            });
            if reset {
                reposition_panes();
            }
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_CAPTURECHANGED => {
            if msg == WM_CAPTURECHANGED {
                forget_gesture_capture(hwnd);
            }
            if take_pending_gesture_cancel() {
                return LRESULT(0);
            }
            let ended = APP.with_borrow_mut(|slot| {
                slot.as_mut()
                    .and_then(|app| app.dragging_splitter.take())
                    .map(|(_, id)| id)
            });
            if let Some(id) = ended {
                release_gesture_capture(Some(id));
                invalidate_rect(hwnd, None);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wp.0 & 0xFFFF;
            dispatch_command(cmd);
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wp.0 as u16;
            if let Some(cmd) = match_global_shortcut(vk, msg == WM_SYSKEYDOWN, false) {
                dispatch_command(cmd);
                return LRESULT(0);
            }
            // SAFETY: Default key handling.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_MOUSEWHEEL => {
            let pt = screen_to_client(hwnd, lparam_point(lp));
            let delta = wparam_wheel_delta(wp);
            let sync = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                let geom =
                    app.layout
                        .compute(app.client_w, app.pane_area_height(), app.theme.splitter_px);
                let idx = geom
                    .panes
                    .iter()
                    .position(|r| r.contains(pt.x, pt.y))
                    .unwrap_or(app.active_pane);
                let pane = app.panes.get_mut(idx)?;
                pane.on_wheel(delta, &app.theme)
            });
            if let Some(s) = sync {
                s.apply();
                invalidate_rect(s.hwnd, None);
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wp.0 & 0xFFFF) as u32;
            let suggested = if lp.0 != 0 {
                // SAFETY: Non-null `lParam` in `WM_DPICHANGED` points to suggested `RECT`.
                Some(unsafe { *(lp.0 as *const RECT) })
            } else {
                None
            };
            let (syncs, font_updates) = APP.with_borrow_mut(|slot| {
                let Some(app) = slot.as_mut() else {
                    return (Vec::new(), Vec::new());
                };
                if let Ok(new_theme) = Theme::for_dpi(new_dpi.max(96)) {
                    app.theme = new_theme;
                }
                let raw_font = app.theme.font.as_raw();
                let edits: Vec<(HWND, windows::Win32::Graphics::Gdi::HFONT)> = app
                    .panes
                    .iter()
                    .map(|p| (p.edit_hwnd(), raw_font))
                    .collect();
                let syncs: Vec<PaneUiSync> = app
                    .panes
                    .iter_mut()
                    .map(|p| p.on_dpi_changed(&app.theme))
                    .collect();
                (syncs, edits)
            });
            for (edit_h, hfont) in font_updates {
                // SAFETY: `edit_h` is our owned child EDIT control and `hfont` is owned by `app.theme`.
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::SendMessageW(
                        edit_h,
                        windows::Win32::UI::WindowsAndMessaging::WM_SETFONT,
                        Some(WPARAM(hfont.0 as usize)),
                        Some(LPARAM(1)),
                    );
                }
            }
            if let Some(rc) = suggested {
                set_window_bounds(hwnd, rc);
            }
            reposition_panes();
            for s in syncs {
                s.apply();
            }
            LRESULT(0)
        }
        WM_APP_LOADED => {
            drain_io_events();
            LRESULT(0)
        }
        WM_APP_WATCH => {
            drain_watch_events();
            LRESULT(0)
        }
        WM_APP_FILEOP => {
            drain_file_op_events();
            LRESULT(0)
        }
        WM_APP_CONFIG => {
            drain_config_events();
            LRESULT(0)
        }
        WM_APP_CAPTURE_REFUSED => {
            show_warning_banner(
                "Too many operations are waiting for file identity checks. Try again shortly.",
            );
            LRESULT(0)
        }
        WM_APP_PERF => {
            run_perf_action(wp.0);
            LRESULT(0)
        }
        #[cfg(feature = "soak")]
        WM_APP_SOAK => {
            step_soak();
            LRESULT(0)
        }
        #[cfg(feature = "soak")]
        WM_TIMER if wp.0 == crate::soak::SOAK_ACK_TIMER_ID => {
            step_soak();
            LRESULT(0)
        }
        WM_TIMER if wp.0 == crate::perf::CHURN_TIMER_ID => {
            let next = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                let evictions = app.icons.evictions();
                app.perf.as_mut()?.churn_settled(evictions)
            });
            if let Some(a) = next {
                post_message(hwnd, WM_APP_PERF, WPARAM(a as usize), LPARAM(0));
            }
            LRESULT(0)
        }
        WM_APP_ICONS => {
            let visible = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                app.icons.drain().then(|| {
                    app.panes[..app.visible_panes.min(app.panes.len())]
                        .iter()
                        .map(Pane::hwnd)
                        .collect::<Vec<_>>()
                })
            });
            for h in visible.into_iter().flatten() {
                invalidate_rect(h, None);
            }
            #[cfg(feature = "soak")]
            wake_soak_if_active();
            LRESULT(0)
        }
        WM_NOTIFY => {
            let action = APP.with_borrow(|slot| {
                let app = slot.as_ref()?;
                let hwnds: Vec<HWND> = app.panes.iter().map(Pane::hwnd).collect();
                let counts: Vec<usize> = app.panes.iter().map(|p| p.view().len()).collect();
                // SAFETY: `lp` is the `WM_NOTIFY` payload; validated strictly per §1.3.
                if unsafe {
                    handle_query_text(lp, &hwnds, &counts, 3, |pane_idx, row, col| {
                        let pane = app.panes.get(pane_idx)?;
                        let entry_idx = pane.view().entry_index(row)?;
                        let entry = pane.listing().get(entry_idx)?;
                        match col {
                            0 => Some(pane.listing().name_utf16(entry).to_vec()),
                            _ => None,
                        }
                    })
                }
                .is_some()
                {
                    return None;
                }
                unsafe { decode_pane_notify(lp, &hwnds, &counts) }
            });
            if let Some(act) = action {
                match act {
                    PaneNotifyAction::PaneActivated { pane_index } => {
                        activate_pane(pane_index, false);
                    }
                    PaneNotifyAction::RowActivated { pane_index, row } => {
                        activate_pane(pane_index, false);
                        let target = APP.with_borrow(|slot| {
                            slot.as_ref()?
                                .panes
                                .get(pane_index)?
                                .subfolder_path_for_row(row)
                        });
                        if let Some(sub) = target {
                            navigate_pane(pane_index, sub, true);
                        }
                    }
                    PaneNotifyAction::GoUp { pane_index } => {
                        go_up(pane_index);
                    }
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            finish_main_window(hwnd);
            LRESULT(0)
        }
        _ => {
            // SAFETY: Standard Win32 default message processing.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}

/// Main-window teardown for `WM_DESTROY`: saves the session off the UI thread with a bounded
/// wait, drops app state, and quits the message loop.
fn finish_main_window(hwnd: HWND) {
    // Snapshot session BEFORE tearing down panes while child state and window placement
    // are still intact, then run validated session save off the UI thread with bounded
    // shutdown wait (`ConfigWorker::shutdown_and_save`). Never call the blocking file
    // logger on the UI thread during shutdown.
    let (session_save, mut config_worker, taken) = APP.with_borrow_mut(|slot| {
        let save = slot.as_ref().and_then(|app| {
            // Write `session.toml` on close ONLY if the persisted snapshot differs from
            // the baseline, so neither input events nor an unchanged restored session can
            // overwrite another instance's file. A file proven absent at startup is
            // created create-only (never replacing one another instance made meanwhile).
            let create_only = !app.saved_session_exists;
            let may_persist_session = create_only || app.session_snapshot_changed();
            if app.save_session_on_exit
                && !app.config_pending
                && !app.session_write_protected
                && may_persist_session
            {
                let path_opt = app.config_paths.as_ref().map(|p| p.session_path.clone());
                if path_opt.is_some() || app.resolve_default_config {
                    Some((path_opt, snapshot_session(app, hwnd), create_only))
                } else {
                    None
                }
            } else {
                if app.save_session_on_exit && app.config_pending {
                    qx_core::logging::warn_nonblocking(
                        module_path!(),
                        "skipping session.toml save because startup config load did not finish before shutdown",
                    );
                }
                None
            }
        });
        let worker = slot.as_mut().and_then(|app| app.config_worker.take());
        if let Some(app) = slot.as_ref() {
            app.alive.store(false, Ordering::Release);
        }
        (save, worker, slot.take())
    });
    // Teardown runs once per app: a second call (window already torn down) does nothing.
    if taken.is_none() {
        return;
    }
    #[cfg(test)]
    tests::MAIN_DESTROYS.set(tests::MAIN_DESTROYS.get() + 1);
    drop(taken);
    if let Some(ref mut worker) = config_worker {
        let _ = worker.shutdown_and_save(session_save);
    }
    drop(config_worker);
    post_quit_message(0);
    let _ = DEFERRED.try_with(|d| d.reset(0));
}

extern "system" fn list_pane_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if let Some(r) = handle_while_busy(WndKind::Pane, hwnd, msg, wp, lp) {
        return r;
    }
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => {
            close_all_inline_renames();
            let w = (lp.0 & 0xFFFF) as i16 as i32;
            let h = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
            let sync = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                let pane = app.panes.iter_mut().find(|p| p.hwnd() == hwnd)?;
                Some(pane.on_resize(w, h, &app.theme))
            });
            if let Some(s) = sync {
                s.apply();
            }
            LRESULT(0)
        }
        WM_PAINT => {
            // `BeginPaint` may send `WM_NCPAINT`/`WM_ERASEBKGND`: begin it before borrowing `APP`.
            let Ok(paint_dc) = PaintDc::begin(hwnd) else {
                return LRESULT(0);
            };
            let pending = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                let pane = app.panes.iter_mut().find(|p| p.hwnd() == hwnd)?;
                pane.paint(&app.theme, &mut app.icons)
            });
            // Icons are drawn, the frame presented and the paint ended with `APP` released
            // (`ImageList_Draw` may pump messages).
            let back_buffer = pending.map(|p| p.finish(&paint_dc));
            end_paint(paint_dc);
            let (uia_events, stale) = APP.with_borrow_mut(|slot| {
                if let Some(app) = slot.as_mut()
                    && let Some(pane) = app.panes.iter_mut().find(|p| p.hwnd() == hwnd)
                {
                    let stale = back_buffer.is_some_and(|bb| !pane.restore_back_buffer(bb));
                    let events = pane.take_uia_events();
                    if let Some(probe) = app.perf.as_mut()
                        && (!app.config_pending || app.cli_override)
                    {
                        let visible = app.visible_panes.min(app.panes.len());
                        let p0 = &app.panes[0];
                        if probe.matches_expected_start(visible, p0.path()) {
                            let all_done = app.panes[..visible].iter().all(|p| !p.loading);
                            if p0.hwnd() == hwnd {
                                probe.maybe_start_keys(
                                    hwnd.0 as isize,
                                    p0.view().len(),
                                    p0.loading,
                                );
                            }
                            let action = probe.after_paint(
                                p0.hwnd() == hwnd,
                                p0.view().len(),
                                p0.loading,
                                all_done,
                            );
                            if let Some(a) = action {
                                post_message(
                                    app.main_hwnd,
                                    WM_APP_PERF,
                                    WPARAM(a as usize),
                                    LPARAM(0),
                                );
                            }
                        }
                    }
                    (events, stale)
                } else {
                    (None, false)
                }
            });
            if stale {
                // A paint nested inside `finish` presented a newer frame before ours.
                invalidate_rect(hwnd, None);
            }
            // Raised after painting, with `APP` released: UIA may call back into the provider.
            if let Some((root, rows_changed, selected)) = uia_events {
                if rows_changed {
                    root.raise_children_invalidated();
                }
                if let Some(row) = selected {
                    let focused = qx_win::user::get_focus() == Some(hwnd);
                    qx_win::uia::raise_row_selected(hwnd, &UIA_SOURCE, row, focused);
                }
            }
            LRESULT(0)
        }
        WM_GETOBJECT => {
            if lp.0 as i32 == qx_win::uia::ROOT_OBJECT_ID {
                let root = APP
                    .try_with_borrow_mut(|slot| {
                        let pane = slot.as_mut()?.panes.iter_mut().find(|p| p.hwnd() == hwnd)?;
                        Some(
                            pane.uia
                                .get_or_insert_with(|| qx_win::uia::UiaRoot::new(hwnd, &UIA_SOURCE))
                                .handle(),
                        )
                    })
                    .flatten();
                if let Some(root) = root {
                    return root.answer_get_object(hwnd, wp, lp);
                }
            }
            // SAFETY: Default handling for other object ids (MSAA proxies).
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_APP_UIA_INVOKE => {
            let target = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                let main_hwnd = app.main_hwnd;
                let pane = app.panes.iter_mut().find(|p| p.hwnd() == hwnd)?;
                // Activate only the item the provider named, wherever it sits now, and only in
                // the same load; a reload or a removed item cancels the request.
                let item = pane.uia_invoke.take()?;
                let row = uia_row_of_item(pane, &item)?;
                let sync = pane.select_row(Some(row), &app.theme);
                Some((main_hwnd, pane.id, row, sync))
            });
            if let Some((parent, id, row, sync)) = target {
                if let Some(s) = sync {
                    s.apply();
                }
                invalidate_rect(hwnd, None);
                let mut payload = NmRowActivated {
                    hdr: NMHDR {
                        hwndFrom: hwnd,
                        idFrom: id,
                        code: QXN_ROW_ACTIVATED,
                    },
                    row,
                };
                // SAFETY: `APP` is not borrowed; `NmRowActivated` is `#[repr(C)]` starting with `NMHDR`.
                unsafe {
                    send_notify(parent, id, &mut payload);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            qx_win::uia::release_window(hwnd);
            LRESULT(0)
        }
        WM_TIMER => {
            if wp.0 == SLOW_NET_TIMER_ID {
                let need_inv = APP.with_borrow_mut(|slot| {
                    let app = slot.as_mut()?;
                    let pane = app.panes.iter_mut().find(|p| p.hwnd() == hwnd)?;
                    Some(pane.on_slow_timer_fired())
                });
                if need_inv == Some(true) {
                    invalidate_rect(hwnd, None);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            close_all_inline_renames();
            let delta = wparam_wheel_delta(wp);
            let sync = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                let pane = app.panes.iter_mut().find(|p| p.hwnd() == hwnd)?;
                pane.on_wheel(delta, &app.theme)
            });
            if let Some(s) = sync {
                s.apply();
                invalidate_rect(hwnd, None);
            }
            LRESULT(0)
        }
        WM_VSCROLL => {
            close_all_inline_renames();
            let code = (wp.0 & 0xFFFF) as u32;
            let track_pos = if code == SB_THUMBTRACK.0 as u32 || code == SB_THUMBPOSITION.0 as u32 {
                Some(get_vscroll_track_pos(hwnd))
            } else {
                None
            };
            let sync = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                let pane = app.panes.iter_mut().find(|p| p.hwnd() == hwnd)?;
                let line = app.theme.row_height;
                let page = (pane.list_height(&app.theme) - line).max(line);
                let cur_y = pane.scroll_y();
                let next_y = match code {
                    c if c == SB_LINEUP.0 as u32 => cur_y.saturating_sub(line),
                    c if c == SB_LINEDOWN.0 as u32 => cur_y.saturating_add(line),
                    c if c == SB_PAGEUP.0 as u32 => cur_y.saturating_sub(page),
                    c if c == SB_PAGEDOWN.0 as u32 => cur_y.saturating_add(page),
                    c if c == SB_TOP.0 as u32 => 0,
                    c if c == SB_BOTTOM.0 as u32 => pane.max_scroll_y(&app.theme),
                    c if c == SB_THUMBTRACK.0 as u32 || c == SB_THUMBPOSITION.0 as u32 => {
                        track_pos.unwrap_or(cur_y)
                    }
                    _ => return None,
                };
                pane.set_scroll_y(next_y, &app.theme)
            });
            if let Some(s) = sync {
                s.apply();
                invalidate_rect(hwnd, None);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            close_all_inline_renames();
            let pt = lparam_point(lp);
            let screen_pt = client_to_screen(hwnd, pt);
            let ctrl = is_key_down(VK_CONTROL.0);
            let shift = is_key_down(VK_SHIFT.0);
            let click = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                app.user_interacted = true;
                let main_hwnd = app.main_hwnd;
                let pane_idx = app.panes.iter().position(|p| p.hwnd() == hwnd)?;
                let pane = &mut app.panes[pane_idx];
                let hit = pane.hit_test(pt.x, pt.y, &app.theme);
                let mut gesture = None;
                let sync = match hit {
                    PaneHit::Row(row) => {
                        let already_multi = !ctrl
                            && !shift
                            && pane.active_tab().selected_count() > 1
                            && pane.active_tab().is_row_selected(row);
                        let s = if ctrl {
                            pane.toggle_row_selection(row, &app.theme)
                        } else if shift {
                            pane.extend_selection_to(row, &app.theme)
                        } else if already_multi {
                            None
                        } else {
                            pane.select_row(Some(row), &app.theme)
                        };
                        let items = pane.selected_entry_names();
                        if !items.is_empty() {
                            let id = start_gesture();
                            app.drag = Some(InternalDrag {
                                gesture_id: id,
                                src_pane_idx: pane_idx,
                                src_pane_id: pane.id,
                                src_path: pane.path().clone(),
                                src_local_dir: pane.listing().local_dir.clone(),
                                items,
                                capture_id: None,
                                expected_identities: None,
                                clicked_row: row,
                                preserve_multi_until_up: already_multi,
                                start_screen: screen_pt,
                                active: false,
                                target_pane_idx: None,
                                target_folder_row: None,
                                target_dir: None,
                                is_copy: false,
                            });
                            gesture = Some(id);
                        }
                        s
                    }
                    PaneHit::ColumnDivider(col) => {
                        let id = start_gesture();
                        app.dragging_col = Some((pane_idx, col, id));
                        gesture = Some(id);
                        None
                    }
                    PaneHit::Empty => pane.select_row(None, &app.theme),
                    _ => None,
                };
                Some((main_hwnd, pane.id, pane_idx, hit, sync, gesture))
            });
            set_focus(hwnd);
            if let Some((parent, id, pane_idx, hit, sync, gesture)) = click {
                if let Some(s) = sync {
                    s.apply();
                }
                if let Some(g) = gesture {
                    begin_gesture_capture(hwnd, g);
                }
                let mut payload = NmPaneActivated {
                    hdr: NMHDR {
                        hwndFrom: hwnd,
                        idFrom: id,
                        code: QXN_PANE_ACTIVATED,
                    },
                };
                // SAFETY: `APP` is not borrowed; `NmPaneActivated` is `#[repr(C)]` starting with `NMHDR`.
                unsafe {
                    send_notify(parent, id, &mut payload);
                }
                match hit {
                    PaneHit::Tab(t) => switch_tab_in_pane(pane_idx, t),
                    PaneHit::CloseTab(t) => close_tab_in_pane(pane_idx, t),
                    PaneHit::NewTab => open_tab_in_pane(pane_idx, None),
                    PaneHit::Back => go_back(pane_idx),
                    PaneHit::Forward => go_forward(pane_idx),
                    PaneHit::Up => go_up(pane_idx),
                    PaneHit::CancelSlow => cancel_pane_load(pane_idx),
                    PaneHit::LoadDeferred => refresh_pane(pane_idx),
                    PaneHit::ColumnDivider(_) => {}
                    PaneHit::Column(c) => sort_pane(pane_idx, c),
                    PaneHit::Row(_) | PaneHit::Empty => invalidate_rect(hwnd, None),
                }
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let hit_code = (lp.0 & 0xFFFF) as u32;
            if hit_code == HTCLIENT {
                let cursor = APP.with_borrow(|slot| {
                    let app = slot.as_ref()?;
                    if app.dragging_col.is_some() {
                        return Some(app.cursor_we);
                    }
                    let mut pt = POINT::default();
                    // SAFETY: Standard Win32 cursor query.
                    if unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt) }
                        .is_err()
                    {
                        return None;
                    }
                    let client_pt = screen_to_client(hwnd, pt);
                    let pane = app.panes.iter().find(|p| p.hwnd() == hwnd)?;
                    matches!(
                        pane.hit_test(client_pt.x, client_pt.y, &app.theme),
                        PaneHit::ColumnDivider(_)
                    )
                    .then_some(app.cursor_we)
                });
                if let Some(c) = cursor {
                    c.activate();
                    return LRESULT(1);
                }
            }
            // SAFETY: Standard fallback to default window procedure.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_MOUSEMOVE => {
            if take_pending_gesture_cancel() {
                return LRESULT(0);
            }
            let pt = lparam_point(lp);
            let col_dragged = APP.with_borrow_mut(|slot| {
                let Some(app) = slot.as_mut() else {
                    return false;
                };
                if let Some((pane_idx, col, _)) = app.dragging_col {
                    app.user_interacted = true;
                    if let Some(pane) = app.panes.get_mut(pane_idx)
                        && pane.drag_column_divider(col, pt.x, &app.theme)
                    {
                        return true;
                    }
                    return false;
                }
                false
            });
            if col_dragged {
                invalidate_rect(hwnd, None);
                return LRESULT(0);
            }
            let has_drag = APP.with_borrow(|slot| slot.as_ref().is_some_and(|a| a.drag.is_some()));
            if has_drag {
                let screen_pt = client_to_screen(hwnd, pt);
                update_internal_drag(screen_pt);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if take_pending_gesture_cancel() {
                return LRESULT(0);
            }
            let ended_col = APP.with_borrow_mut(|slot| {
                slot.as_mut()
                    .and_then(|a| a.dragging_col.take())
                    .map(|(_, _, id)| id)
            });
            if let Some(id) = ended_col {
                release_gesture_capture(Some(id));
                return LRESULT(0);
            }
            finish_internal_drag();
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            // Capture is leaving this pane (perhaps to another window): release none of it.
            forget_gesture_capture(hwnd);
            // Only this pane's own gesture ends: capture may be moving to a new gesture that
            // another pane has just started.
            let (ended_col, own_drag) = APP
                .with_borrow_mut(|slot| {
                    let a = slot.as_mut()?;
                    let idx = a.panes.iter().position(|p| p.hwnd() == hwnd)?;
                    let ended_col = if a.dragging_col.is_some_and(|(i, _, _)| i == idx) {
                        a.dragging_col.take().map(|(_, _, id)| id)
                    } else {
                        None
                    };
                    Some((
                        ended_col,
                        a.drag.as_ref().is_some_and(|d| d.src_pane_idx == idx),
                    ))
                })
                .unwrap_or((None, false));
            if let Some(id) = ended_col {
                release_gesture_capture(Some(id));
            }
            if own_drag {
                cancel_internal_drag();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            close_all_inline_renames();
            let pt = lparam_point(lp);
            let screen_pt = client_to_screen(hwnd, pt);
            let info = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                let pane_idx = app.panes.iter().position(|p| p.hwnd() == hwnd)?;
                let pane = &mut app.panes[pane_idx];
                let hit = pane.hit_test(pt.x, pt.y, &app.theme);
                let (on_row, sync) = match hit {
                    PaneHit::Row(row) => {
                        let s = if pane.active_tab().is_row_selected(row) {
                            None
                        } else {
                            pane.select_row(Some(row), &app.theme)
                        };
                        (true, s)
                    }
                    _ => (false, None),
                };
                Some((pane_idx, on_row, sync))
            });
            if let Some((pane_idx, on_row, sync)) = info {
                if let Some(s) = sync {
                    s.apply();
                }
                activate_pane(pane_idx, true);
                invalidate_rect(hwnd, None);
                show_pane_context_menu(pane_idx, screen_pt, on_row);
            }
            LRESULT(0)
        }
        WM_CONTEXTMENU => {
            // Only handle keyboard context-menu invocation (Apps key / Shift+F10, lParam = -1);
            // mouse right-click is already handled on `WM_RBUTTONUP` without double-firing.
            let pt = lparam_point(lp);
            if pt.x == -1 && pt.y == -1 {
                close_all_inline_renames();
                let info = APP.with_borrow(|slot| {
                    let app = slot.as_ref()?;
                    let pane_idx = app.panes.iter().position(|p| p.hwnd() == hwnd)?;
                    let pane = &app.panes[pane_idx];
                    let has_sel = pane.active_tab().selected_count() > 0;
                    let anchor = if let Some(row) = pane.selected_row()
                        && let Some(rc) = pane.rename_edit_rect(row, &app.theme)
                    {
                        POINT {
                            x: rc.left + 8,
                            y: rc.bottom,
                        }
                    } else {
                        POINT {
                            x: app.theme.pad_x,
                            y: app.theme.header_height + 4,
                        }
                    };
                    Some((pane_idx, has_sel, client_to_screen(hwnd, anchor)))
                });
                if let Some((pane_idx, has_sel, screen_pt)) = info {
                    show_pane_context_menu(pane_idx, screen_pt, has_sel);
                }
                return LRESULT(0);
            }
            // SAFETY: Default handling for non-keyboard context menu messages.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_MBUTTONDOWN => {
            let pt = lparam_point(lp);
            let target = APP.with_borrow(|slot| {
                let app = slot.as_ref()?;
                let pane_idx = app.panes.iter().position(|p| p.hwnd() == hwnd)?;
                let hit = app.panes[pane_idx].hit_test(pt.x, pt.y, &app.theme);
                match hit {
                    PaneHit::Tab(t) | PaneHit::CloseTab(t) => Some((pane_idx, t)),
                    _ => None,
                }
            });
            if let Some((pane_idx, tab_idx)) = target {
                close_tab_in_pane(pane_idx, tab_idx);
            }
            LRESULT(0)
        }
        WM_XBUTTONDOWN => {
            let xbtn = ((wp.0 >> 16) & 0xFFFF) as u16;
            let idx =
                APP.with_borrow(|slot| slot.as_ref()?.panes.iter().position(|p| p.hwnd() == hwnd));
            if let Some(pane_idx) = idx {
                if xbtn == 1 {
                    go_back(pane_idx);
                } else if xbtn == 2 {
                    go_forward(pane_idx);
                }
            }
            LRESULT(1)
        }
        WM_LBUTTONDBLCLK => {
            let pt = lparam_point(lp);
            let reset_col = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                app.user_interacted = true;
                let pane = app.panes.iter_mut().find(|p| p.hwnd() == hwnd)?;
                if let PaneHit::ColumnDivider(col) = pane.hit_test(pt.x, pt.y, &app.theme) {
                    Some(pane.reset_column_width(col))
                } else {
                    None
                }
            });
            if let Some(changed) = reset_col {
                if changed {
                    invalidate_rect(hwnd, None);
                }
                return LRESULT(0);
            }
            let notify_target = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                let main_hwnd = app.main_hwnd;
                let pane = app.panes.iter_mut().find(|p| p.hwnd() == hwnd)?;
                let row = pane.hit_test_row(pt.y, &app.theme)?;
                let sync = pane.select_row(Some(row), &app.theme);
                Some((main_hwnd, pane.id, row, sync))
            });
            if let Some((parent, id, row, sync)) = notify_target {
                if let Some(s) = sync {
                    s.apply();
                }
                let mut payload = NmRowActivated {
                    hdr: NMHDR {
                        hwndFrom: hwnd,
                        idFrom: id,
                        code: QXN_ROW_ACTIVATED,
                    },
                    row,
                };
                // SAFETY: `APP` is not borrowed; `NmRowActivated` is `#[repr(C)]` starting with `NMHDR`.
                unsafe {
                    send_notify(parent, id, &mut payload);
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            APP.with_borrow_mut(|slot| {
                if let Some(app) = slot.as_mut() {
                    app.user_interacted = true;
                    if let Some(probe) = app.perf.as_mut() {
                        probe.key_handled();
                    }
                }
            });
            let vk = wp.0 as u16;
            let is_sys = msg == WM_SYSKEYDOWN;
            if let Some(cmd) = match_global_shortcut(vk, is_sys, false) {
                dispatch_command(cmd);
                return LRESULT(0);
            }
            if is_sys {
                // SAFETY: Pass unhandled system keys (e.g. Alt+F4, menu mnemonics) to Windows.
                return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
            }
            if vk == VK_BACK.0 {
                let target = APP.with_borrow(|slot| {
                    let app = slot.as_ref()?;
                    let pane = app.panes.iter().find(|p| p.hwnd() == hwnd)?;
                    Some((app.main_hwnd, pane.id))
                });
                if let Some((parent, id)) = target {
                    let mut payload = NmGoUp {
                        hdr: NMHDR {
                            hwndFrom: hwnd,
                            idFrom: id,
                            code: QXN_GO_UP,
                        },
                    };
                    // SAFETY: `APP` is not borrowed.
                    unsafe {
                        send_notify(parent, id, &mut payload);
                    }
                }
                return LRESULT(0);
            }
            if vk == VK_RETURN.0 {
                let target = APP.with_borrow(|slot| {
                    let app = slot.as_ref()?;
                    let pane = app.panes.iter().find(|p| p.hwnd() == hwnd)?;
                    let row = pane.selected_row()?;
                    Some((app.main_hwnd, pane.id, row))
                });
                if let Some((parent, id, row)) = target {
                    let mut payload = NmRowActivated {
                        hdr: NMHDR {
                            hwndFrom: hwnd,
                            idFrom: id,
                            code: QXN_ROW_ACTIVATED,
                        },
                        row,
                    };
                    // SAFETY: `APP` is not borrowed.
                    unsafe {
                        send_notify(parent, id, &mut payload);
                    }
                }
                return LRESULT(0);
            }
            if vk == VK_F5.0 {
                let idx = APP
                    .with_borrow(|slot| slot.as_ref()?.panes.iter().position(|p| p.hwnd() == hwnd));
                if let Some(i) = idx {
                    refresh_pane(i);
                }
                return LRESULT(0);
            }
            if vk == VK_ESCAPE.0 {
                let dragging =
                    APP.with_borrow(|slot| slot.as_ref().is_some_and(|a| a.drag.is_some()));
                if dragging {
                    cancel_internal_drag();
                    return LRESULT(0);
                }
                let idx = APP
                    .with_borrow(|slot| slot.as_ref()?.panes.iter().position(|p| p.hwnd() == hwnd));
                if let Some(i) = idx {
                    cancel_pane_load(i);
                }
                return LRESULT(0);
            }
            let nav_key = match vk {
                k if k == VK_DOWN.0 => Some(NavKey::Down),
                k if k == VK_UP.0 => Some(NavKey::Up),
                k if k == VK_NEXT.0 => Some(NavKey::PageDown),
                k if k == VK_PRIOR.0 => Some(NavKey::PageUp),
                k if k == VK_HOME.0 => Some(NavKey::Home),
                k if k == VK_END.0 => Some(NavKey::End),
                _ => None,
            };
            if let Some(key) = nav_key {
                let shift = is_key_down(VK_SHIFT.0);
                let moved = APP.with_borrow_mut(|slot| {
                    let app = slot.as_mut()?;
                    let pane = app.panes.iter_mut().find(|p| p.hwnd() == hwnd)?;
                    let page_rows =
                        (pane.list_height(&app.theme) / app.theme.row_height).max(1) as usize;
                    let next_row =
                        move_selection(pane.selected_row(), pane.view().len(), page_rows, key)?;
                    pane.type_to_find.clear();
                    Some(if shift {
                        pane.extend_selection_to(next_row, &app.theme)
                    } else {
                        pane.select_row(Some(next_row), &app.theme)
                    })
                });
                if let Some(sync) = moved {
                    if let Some(s) = sync {
                        s.apply();
                    }
                    invalidate_rect(hwnd, None);
                    return LRESULT(0);
                }
            }
            // SAFETY: Default key handling.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_CHAR => {
            let ch = wp.0 as u16;
            if ch >= 0x20 && ch != 0x7F && !is_key_down(VK_CONTROL.0) && !is_key_down(VK_MENU.0) {
                let now = Instant::now();
                let sync = APP.with_borrow_mut(|slot| {
                    let app = slot.as_mut()?;
                    let pane = app.panes.iter_mut().find(|p| p.hwnd() == hwnd)?;
                    let cur = pane.selected_row();
                    let matched = {
                        let tab = pane.tabs.active_tab();
                        pane.type_to_find
                            .push_char(ch, now, &tab.listing, &tab.view, cur)
                    };
                    matched.map(|row| pane.select_row(Some(row), &app.theme))
                });
                if let Some(s_opt) = sync {
                    if let Some(s) = s_opt {
                        s.apply();
                    }
                    invalidate_rect(hwnd, None);
                    return LRESULT(0);
                }
            }
            LRESULT(0)
        }
        _ => {
            // SAFETY: Standard Win32 default message processing.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}

/// Serializes GUI tests that share thread-local `APP` and snapshot process counters.
#[cfg(test)]
pub(crate) static UI_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// UI Automation data source for every list pane (§1.2). Reads `APP` on the UI thread with
/// `try_borrow`, so a call that arrives while state is borrowed reports "not available" instead
/// of panicking.
struct AppUia;

static UIA_SOURCE: AppUia = AppUia;

fn with_pane<R>(hwnd: isize, f: impl FnOnce(&mut App, usize) -> Option<R>) -> Option<R> {
    APP.try_with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        let idx = app.panes.iter().position(|p| p.hwnd().0 as isize == hwnd)?;
        f(app, idx)
    })
    .flatten()
}

/// Current row of a UIA item in `pane`: same load generation and an entry with exactly that
/// name. `None` once it is gone.
fn uia_row_of_item(pane: &Pane, item: &qx_win::uia::UiaItem) -> Option<usize> {
    (item.generation == pane.generation).then_some(())?;
    let entry = pane.listing().find_index_by_name(&item.name)?;
    let e = pane.listing().get(entry)?;
    (pane.listing().name_utf16(e) == item.name.as_slice()).then_some(())?;
    pane.view().row_of_entry(entry)
}

fn pane_hwnd(hwnd: isize) -> HWND {
    HWND(hwnd as *mut core::ffi::c_void)
}

impl qx_win::uia::UiaListSource for AppUia {
    fn list(&self, hwnd: isize) -> Option<qx_win::uia::UiaList> {
        let has_focus = qx_win::user::get_focus() == Some(pane_hwnd(hwnd));
        with_pane(hwnd, |app, idx| {
            let pane = &app.panes[idx];
            let mut name: Vec<u16> = format!("Pane {} files, ", idx + 1).encode_utf16().collect();
            name.extend_from_slice(&pane.active_tab().path_display);
            Some(qx_win::uia::UiaList {
                name,
                rows: pane.view().len(),
                selected: pane.selected_row(),
                has_focus,
            })
        })
    }

    fn row(&self, hwnd: isize, row: usize) -> Option<qx_win::uia::UiaRow> {
        with_pane(hwnd, |app, idx| {
            let App {
                panes,
                icons,
                theme,
                ..
            } = app;
            let pane = &panes[idx];
            let tab = pane.active_tab();
            let entry = tab.listing.get(tab.view.entry_index(row)?)?;
            let is_dir = entry.is_dir();
            let file_name = tab.listing.name_utf16(entry).to_vec();
            let size = if is_dir {
                Vec::new()
            } else {
                crate::list_pane::size_text(entry.size)
            };
            let modified = crate::list_pane::mtime_text(entry.mtime);
            let kind = match icons.type_name(&file_name, is_dir) {
                Some(t) if !t.is_empty() => t.to_vec(),
                _ => {
                    let mut buf = [0u16; 40];
                    let n = crate::list_pane::fallback_type_utf16(&file_name, is_dir, &mut buf);
                    buf[..n].to_vec()
                }
            };
            // Name carries the column values so screen readers speak them on focus.
            let mut name = file_name.clone();
            for (label, value) in [("Size", &size), ("Modified", &modified), ("Type", &kind)] {
                if !value.is_empty() {
                    name.extend(format!(", {label}: ").encode_utf16());
                    name.extend_from_slice(value);
                }
            }
            let top = theme.header_height + (row as i32).saturating_mul(theme.row_height)
                - pane.scroll_y();
            let visible = top + theme.row_height > theme.header_height && top < pane.client_h;
            let rect = visible.then(|| {
                qx_win::user::client_rect_to_screen(
                    pane.hwnd(),
                    RECT {
                        left: 0,
                        top: top.max(theme.header_height),
                        right: pane.client_w,
                        bottom: (top + theme.row_height).min(pane.client_h),
                    },
                )
            });
            Some(qx_win::uia::UiaRow {
                item: qx_win::uia::UiaItem {
                    generation: pane.generation,
                    name: file_name.clone(),
                },
                name,
                cells: [file_name, size, modified, kind],
                selected: tab.selected_row == Some(row),
                rect,
            })
        })
    }

    fn columns(&self, hwnd: isize) -> Option<[qx_win::uia::UiaColumn; qx_win::uia::COLUMNS]> {
        with_pane(hwnd, |app, idx| {
            let pane = &app.panes[idx];
            let spec = pane.sort_spec();
            let cols = pane.column_layout(&app.theme);
            Some(cols.map(|c| {
                qx_win::uia::UiaColumn {
                    name: crate::list_pane::column_label(c.column)
                        .encode_utf16()
                        .collect(),
                    status: if spec.column == c.column {
                        let dir = if spec.descending {
                            "descending"
                        } else {
                            "ascending"
                        };
                        format!("Sorted {dir}").encode_utf16().collect()
                    } else {
                        Vec::new()
                    },
                    rect: qx_win::user::client_rect_to_screen(
                        pane.hwnd(),
                        RECT {
                            left: c.hit_left.max(0),
                            top: app.theme.nav_bottom,
                            right: c.hit_right.max(0),
                            bottom: app.theme.header_height,
                        },
                    ),
                }
            }))
        })
    }

    fn hit_test(&self, hwnd: isize, x: i32, y: i32) -> Option<qx_win::uia::UiaHit> {
        let pt = screen_to_client(pane_hwnd(hwnd), windows::Win32::Foundation::POINT { x, y });
        with_pane(hwnd, |app, idx| {
            match app.panes[idx].hit_test(pt.x, pt.y, &app.theme) {
                PaneHit::Row(r) => Some(qx_win::uia::UiaHit::Row(r)),
                PaneHit::Column(c) => SortColumn::ALL
                    .iter()
                    .position(|&k| k == c)
                    .map(qx_win::uia::UiaHit::Header),
                _ => None,
            }
        })
    }

    fn select(&self, hwnd: isize, row: Option<usize>) {
        let sync = with_pane(hwnd, |app, idx| {
            Some(app.panes[idx].select_row(row, &app.theme))
        });
        if let Some(s) = sync.flatten() {
            s.apply();
        }
        invalidate_rect(pane_hwnd(hwnd), None);
    }

    fn row_of_item(&self, hwnd: isize, item: &qx_win::uia::UiaItem) -> Option<usize> {
        with_pane(hwnd, |app, idx| uia_row_of_item(&app.panes[idx], item))
    }

    fn invoke(&self, hwnd: isize, _row: usize, item: qx_win::uia::UiaItem) -> bool {
        // One request at a time: a second Invoke before the first is dispatched is rejected
        // instead of silently replacing it.
        let stored = with_pane(hwnd, |app, idx| {
            let slot = &mut app.panes[idx].uia_invoke;
            slot.is_none().then(|| *slot = Some(item))
        });
        if stored.is_some() {
            post_message(pane_hwnd(hwnd), WM_APP_UIA_INVOKE, WPARAM(0), LPARAM(0));
        }
        stored.is_some()
    }

    fn scroll_into_view(&self, hwnd: isize, row: usize) {
        let sync = with_pane(hwnd, |app, idx| {
            let pane = &mut app.panes[idx];
            let top = (row as i32).saturating_mul(app.theme.row_height);
            let list_h = pane.list_height(&app.theme);
            let y = pane.scroll_y();
            if top < y {
                pane.set_scroll_y(top, &app.theme)
            } else if top + app.theme.row_height > y + list_h {
                pane.set_scroll_y(top + app.theme.row_height - list_h, &app.theme)
            } else {
                None
            }
        });
        if let Some(s) = sync {
            s.apply();
            invalidate_rect(pane_hwnd(hwnd), None);
        }
    }

    fn sort(&self, hwnd: isize, column: usize) {
        let idx = with_pane(hwnd, |_, idx| Some(idx));
        if let (Some(idx), Some(&c)) = (idx, SortColumn::ALL.get(column)) {
            sort_pane(idx, c);
        }
    }

    fn focus(&self, hwnd: isize) {
        set_focus(pane_hwnd(hwnd));
    }
}

#[cfg(feature = "soak")]
fn wake_soak_if_active() {
    let main = APP.with_borrow(|slot| {
        let app = slot.as_ref()?;
        app.soak.as_ref()?;
        Some(app.main_hwnd)
    });
    if let Some(h) = main {
        post_message(h, WM_APP_SOAK, WPARAM(0), LPARAM(0));
    }
}

#[cfg(feature = "soak")]
fn submit_soak_copy(src_dir: WidePath, seed_name: Vec<u16>, dst_dir: WidePath) -> Option<u64> {
    let target_done = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        let pane_id = app.panes.first()?.id;
        let local_dir = app.panes.first()?.listing().local_dir.clone();
        let req_id = app.enqueue_identity_capture(
            pane_id,
            src_dir.clone(),
            local_dir,
            vec![seed_name.clone()],
            CaptureStore::None,
        )?;
        let target = app.file_op_completions.saturating_add(1);
        app.issue(
            IssuedAction::Submit {
                request: FileOpRequest::Copy {
                    items: vec![(src_dir, seed_name)],
                    dst_dir,
                },
                require_identities: true,
            },
            Need::Capture(req_id),
        );
        Some(target)
    });
    pump_issued_ops();
    target_done
}

#[cfg(feature = "soak")]
fn submit_soak_delete(dst_dir: WidePath, seed_name: Vec<u16>) -> Option<u64> {
    let target_done = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        let pane_id = app.panes.first()?.id;
        let req_id = app.enqueue_identity_capture(
            pane_id,
            dst_dir.clone(),
            None,
            vec![seed_name.clone()],
            CaptureStore::None,
        )?;
        let target = app.file_op_completions.saturating_add(1);
        app.issue(
            IssuedAction::Submit {
                request: FileOpRequest::PermanentDelete {
                    items: vec![(dst_dir, seed_name)],
                },
                require_identities: true,
            },
            Need::Capture(req_id),
        );
        Some(target)
    });
    pump_issued_ops();
    target_done
}

#[cfg(feature = "soak")]
fn fail_soak_run(main_hwnd: HWND, reason: &str) {
    log::error!("soak failed: {reason}");
    SOAK_FAILED.store(true, Ordering::Release);
    APP.with_borrow_mut(|slot| {
        if let Some(app) = slot.as_mut()
            && let Some(soak) = app.soak.as_mut()
        {
            soak.failed = true;
            soak.ack_timer = None;
            soak.phase = crate::soak::SoakPhase::Done;
            soak.write_mark(&format!("error={reason}"));
        }
    });
    post_message(main_hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
}

#[cfg(feature = "soak")]
fn step_soak() {
    use crate::soak::{
        EXPECTED_F10K_ROWS, SOAK_ACK_TIMER_ID, SoakAckDecision, SoakIterDecision, SoakPhase,
        SoakRunner,
    };
    use qx_win::user::TimerGuard;

    enum SoakAction {
        None,
        Repost,
        PaintAndRepost(HWND),
        EmitSample {
            pane0: HWND,
            main_hwnd: HWND,
            iter: u64,
            wait_ack: bool,
            is_final: bool,
        },
        OpenTabAndNav(WidePath),
        SortAll,
        SwitchTo2And4,
        Layout1AndBack,
        CloseTabAndOpenRename,
        CloseRenameAndCopy {
            main_hwnd: HWND,
            src: WidePath,
            dst: WidePath,
            seed: Vec<u16>,
        },
        DeleteCopied {
            main_hwnd: HWND,
            dst: WidePath,
            seed: Vec<u16>,
        },
        StartWindowsMenu(WidePath),
        Fail {
            main_hwnd: HWND,
            reason: String,
        },
        Exit(HWND),
    }

    let action = APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return SoakAction::None;
        };
        let Some(soak) = app.soak.as_mut() else {
            return SoakAction::None;
        };

        match soak.phase {
            SoakPhase::WaitInit => {
                if let Some(p0) = app.panes.first()
                    && !p0.loading
                {
                    if let Some(ref err) = p0.active_tab().error_text {
                        return SoakAction::Fail {
                            main_hwnd: app.main_hwnd,
                            reason: format!(
                                "initial soak directory load failed: {}",
                                String::from_utf16_lossy(err)
                            ),
                        };
                    }
                    if p0.active_tab().listing_loaded {
                        soak.phase = SoakPhase::OpenTabAndNav10k;
                        return SoakAction::Repost;
                    }
                }
                SoakAction::None
            }
            SoakPhase::OpenTabAndNav10k => {
                let f10k = soak.cfg.f10k_dir.clone();
                soak.phase = SoakPhase::Wait10kLoad;
                SoakAction::OpenTabAndNav(f10k)
            }
            SoakPhase::Wait10kLoad => {
                if let Some(p0) = app.panes.first()
                    && !p0.loading
                {
                    if let Some(ref err) = p0.active_tab().error_text {
                        return SoakAction::Fail {
                            main_hwnd: app.main_hwnd,
                            reason: format!(
                                "f10k listing failed: {}",
                                String::from_utf16_lossy(err)
                            ),
                        };
                    }
                    if p0.active_tab().listing_loaded {
                        let rows = p0.view().len();
                        if rows < EXPECTED_F10K_ROWS {
                            return SoakAction::Fail {
                                main_hwnd: app.main_hwnd,
                                reason: format!(
                                    "f10k listing returned {rows} rows, expected >= {EXPECTED_F10K_ROWS}"
                                ),
                            };
                        }
                        let h = p0.hwnd();
                        soak.phase = SoakPhase::SortColumns;
                        return SoakAction::PaintAndRepost(h);
                    }
                }
                SoakAction::None
            }
            SoakPhase::SortColumns => {
                soak.phase = SoakPhase::SwitchLayouts;
                SoakAction::SortAll
            }
            SoakPhase::SwitchLayouts => {
                soak.phase = SoakPhase::WaitLayout4;
                SoakAction::SwitchTo2And4
            }
            SoakPhase::WaitLayout4 => {
                let vis = app.visible_panes.min(app.panes.len());
                if vis == 4 && app.panes[..vis].iter().all(|p| !p.loading) {
                    soak.phase = SoakPhase::BackAndCloseTab;
                    return SoakAction::Repost;
                }
                SoakAction::None
            }
            SoakPhase::BackAndCloseTab => {
                soak.phase = SoakPhase::WaitBackLoad;
                SoakAction::Layout1AndBack
            }
            SoakPhase::WaitBackLoad => {
                if let Some(p0) = app.panes.first()
                    && !p0.loading
                {
                    if let Some(ref err) = p0.active_tab().error_text {
                        return SoakAction::Fail {
                            main_hwnd: app.main_hwnd,
                            reason: format!(
                                "back navigation failed: {}",
                                String::from_utf16_lossy(err)
                            ),
                        };
                    }
                    if p0.active_tab().listing_loaded {
                        soak.phase = SoakPhase::CloseTabAndOpenRename;
                        return SoakAction::Repost;
                    }
                }
                SoakAction::None
            }
            SoakPhase::CloseTabAndOpenRename => {
                soak.phase = SoakPhase::CloseRenameAndCopy;
                SoakAction::CloseTabAndOpenRename
            }
            SoakPhase::CloseRenameAndCopy => {
                let src = soak.cfg.src_dir.clone();
                let dst = soak.cfg.dst_dir.clone();
                let seed = soak.cfg.seed_name.clone();
                SoakAction::CloseRenameAndCopy {
                    main_hwnd: app.main_hwnd,
                    src,
                    dst,
                    seed,
                }
            }
            SoakPhase::WaitCopy { target_completions } => {
                if app.file_op_completions >= target_completions && app.pending_captures.is_empty()
                {
                    if !app.last_file_op_ok {
                        return SoakAction::Fail {
                            main_hwnd: app.main_hwnd,
                            reason: format!(
                                "soak copy failed at iter {}: {}",
                                soak.completed_iters + 1,
                                app.last_file_op_summary
                            ),
                        };
                    }
                    soak.phase = SoakPhase::DeleteCopied;
                    return SoakAction::Repost;
                }
                SoakAction::None
            }
            SoakPhase::DeleteCopied => {
                let dst = soak.cfg.dst_dir.clone();
                let seed = soak.cfg.seed_name.clone();
                SoakAction::DeleteCopied {
                    main_hwnd: app.main_hwnd,
                    dst,
                    seed,
                }
            }
            SoakPhase::WaitDelete { target_completions } => {
                if app.file_op_completions >= target_completions && app.pending_captures.is_empty()
                {
                    if !app.last_file_op_ok {
                        return SoakAction::Fail {
                            main_hwnd: app.main_hwnd,
                            reason: format!(
                                "soak delete failed at iter {}: {}",
                                soak.completed_iters + 1,
                                app.last_file_op_summary
                            ),
                        };
                    }
                    if soak.cfg.windows_menu {
                        let file_path = soak.cfg.src_dir.join_child(&soak.cfg.seed_name);
                        soak.phase = SoakPhase::WaitWindowsMenu;
                        return SoakAction::StartWindowsMenu(file_path);
                    }
                    // Count an iteration ONLY after f10k listing, copy, AND delete all succeeded.
                    match soak.finish_iteration() {
                        SoakIterDecision::EmitSample {
                            iter,
                            wait_ack,
                            is_final,
                        } => {
                            let pane0 = app.panes.first().map_or(HWND::default(), Pane::hwnd);
                            return SoakAction::EmitSample {
                                pane0,
                                main_hwnd: app.main_hwnd,
                                iter,
                                wait_ack,
                                is_final,
                            };
                        }
                        SoakIterDecision::Continue => return SoakAction::Repost,
                    }
                }
                SoakAction::None
            }
            SoakPhase::WaitWindowsMenu => {
                if soak.windows_menu_finished() {
                    soak.windows_menu_done = None;
                    match soak.finish_iteration() {
                        SoakIterDecision::EmitSample {
                            iter,
                            wait_ack,
                            is_final,
                        } => {
                            let pane0 = app.panes.first().map_or(HWND::default(), Pane::hwnd);
                            return SoakAction::EmitSample {
                                pane0,
                                main_hwnd: app.main_hwnd,
                                iter,
                                wait_ack,
                                is_final,
                            };
                        }
                        SoakIterDecision::Continue => return SoakAction::Repost,
                    }
                }
                SoakAction::None
            }
            SoakPhase::WaitAck { iter, is_final } => match soak.poll_ack(iter, is_final) {
                SoakAckDecision::Waiting => SoakAction::None,
                SoakAckDecision::Continue => SoakAction::Repost,
                SoakAckDecision::Exit { .. } => SoakAction::Exit(app.main_hwnd),
            },
            SoakPhase::Done => SoakAction::None,
        }
    });

    match action {
        SoakAction::None => {}
        SoakAction::Repost => wake_soak_if_active(),
        SoakAction::PaintAndRepost(h) => {
            if !h.is_invalid() {
                invalidate_rect(h, None);
                qx_win::user::update_window(h);
            }
            wake_soak_if_active();
        }
        SoakAction::EmitSample {
            pane0,
            main_hwnd,
            iter,
            wait_ack,
            is_final,
        } => {
            // Paint Pane 0 synchronously at full 1-pane size BEFORE writing `sample=` so the
            // back buffer is always in the exact same state at every checkpoint (no low-priority
            // WM_PAINT race). Never call soak-only heap compaction before taking the §4.6 sample.
            if !pane0.is_invalid() {
                invalidate_rect(pane0, None);
                qx_win::user::update_window(pane0);
            }
            APP.with_borrow_mut(|slot| {
                if let Some(app) = slot.as_mut()
                    && let Some(soak) = app.soak.as_mut()
                {
                    soak.write_mark(&SoakRunner::format_sample_mark(iter, is_final));
                    if wait_ack {
                        if soak.ack_timer.is_none() {
                            soak.ack_timer =
                                TimerGuard::start(main_hwnd, SOAK_ACK_TIMER_ID, 15).ok();
                        }
                    } else if is_final {
                        soak.write_mark(&format!("done={iter}"));
                    }
                }
            });
            if !wait_ack {
                if is_final {
                    post_message(main_hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                } else {
                    wake_soak_if_active();
                }
            }
        }
        SoakAction::OpenTabAndNav(f10k) => {
            dispatch_command(CMD_LAYOUT_1);
            dispatch_command(CMD_TAB_NEW);
            navigate_pane(0, f10k, true);
        }
        SoakAction::SortAll => {
            dispatch_command(CMD_SORT_SIZE);
            dispatch_command(CMD_SORT_MODIFIED);
            dispatch_command(CMD_SORT_TYPE);
            dispatch_command(CMD_SORT_NAME);
            wake_soak_if_active();
        }
        SoakAction::SwitchTo2And4 => {
            dispatch_command(CMD_LAYOUT_2H);
            dispatch_command(CMD_LAYOUT_4);
            wake_soak_if_active();
        }
        SoakAction::Layout1AndBack => {
            dispatch_command(CMD_LAYOUT_1);
            dispatch_command(CMD_NAV_BACK);
        }
        SoakAction::CloseTabAndOpenRename => {
            dispatch_command(CMD_TAB_CLOSE);
            // Select row 0 (`soak-seed.txt`) in pane 0 and open inline rename box.
            let sync = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                let pane = app.panes.first_mut()?;
                let s = pane.select_row(Some(0), &app.theme);
                Some((pane.hwnd(), s))
            });
            if let Some((h, s)) = sync {
                if let Some(sc) = s {
                    sc.apply();
                }
                invalidate_rect(h, None);
            }
            dispatch_command(CMD_FILE_RENAME);
            wake_soak_if_active();
        }
        SoakAction::CloseRenameAndCopy {
            main_hwnd,
            src,
            dst,
            seed,
        } => {
            close_all_inline_renames();
            if let Some(target) = submit_soak_copy(src, seed, dst) {
                APP.with_borrow_mut(|slot| {
                    if let Some(app) = slot.as_mut()
                        && let Some(soak) = app.soak.as_mut()
                    {
                        soak.phase = SoakPhase::WaitCopy {
                            target_completions: target,
                        };
                    }
                });
            } else {
                fail_soak_run(main_hwnd, "failed to submit soak copy operation");
            }
        }
        SoakAction::DeleteCopied {
            main_hwnd,
            dst,
            seed,
        } => {
            if let Some(target) = submit_soak_delete(dst, seed) {
                APP.with_borrow_mut(|slot| {
                    if let Some(app) = slot.as_mut()
                        && let Some(soak) = app.soak.as_mut()
                    {
                        soak.phase = SoakPhase::WaitDelete {
                            target_completions: target,
                        };
                    }
                });
            } else {
                fail_soak_run(main_hwnd, "failed to submit soak delete operation");
            }
        }
        SoakAction::StartWindowsMenu(file_path) => {
            APP.with_borrow_mut(|slot| {
                if let Some(app) = slot.as_mut()
                    && let Some(soak) = app.soak.as_mut()
                {
                    let plain: Vec<WideCString> =
                        file_path.plain_shell_cstr().into_iter().collect();
                    soak.windows_menu_done = Some(app.icons.exercise_context_menu(plain));
                }
            });
        }
        SoakAction::Fail { main_hwnd, reason } => {
            fail_soak_run(main_hwnd, &reason);
        }
        SoakAction::Exit(main_hwnd) => {
            post_message(main_hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::{Barrier, Condvar, Mutex};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SendMessageW, TranslateMessage,
    };

    pub(crate) use super::UI_TEST_LOCK;
    type AnswerPrompt = fn(&FileOpPrompt) -> PromptReply;

    pub(super) fn note_drain_enter() {
        let (n, depth, max) = DRAINS.get();
        DRAINS.set((n + 1, depth + 1, max.max(depth + 1)));
    }

    pub(super) fn note_drain_exit() {
        let (n, depth, max) = DRAINS.get();
        DRAINS.set((n, depth - 1, max));
    }

    thread_local! {
        /// Main-window teardowns completed on this thread.
        pub(super) static MAIN_DESTROYS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static DELETE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static FOLDER_SET_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// File drags that ended in a queued copy or move.
        pub(super) static DROPS_COMMITTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// Lets a test destroy the main window under a borrow without the debug assertion.
        pub(super) static ALLOW_BUSY_DESTROY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Drains started, drains running now, and the most ever running at once.
        static DRAINS: std::cell::Cell<(usize, usize, usize)> = const { std::cell::Cell::new((0, 0, 0)) };
        /// Called right before every `EndPaint`.
        pub(super) static BEFORE_END_PAINT: std::cell::Cell<Option<fn()>> =
            const { std::cell::Cell::new(None) };
        /// Answers file-op prompts instead of showing the modal dialog.
        pub(super) static ANSWER_PROMPT: std::cell::Cell<Option<AnswerPrompt>> =
            const { std::cell::Cell::new(None) };
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn create(prefix: &str, files: usize) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            for i in 0..files {
                let _ =
                    std::fs::File::create_new(dir.join(format!("file_{i:04}_테스트.txt"))).unwrap();
            }
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn pump_pending_messages() {
        let mut msg = MSG::default();
        // SAFETY: Standard non-blocking UI message pump for tests.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            pump_pending_messages();
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        pump_pending_messages();
        pred()
    }

    /// Paints pane 0 the way `WM_PAINT` does (icons drawn with `APP` released) and returns
    /// whether it used blit scrolling.
    fn paint_pane0_for_test() -> bool {
        let hwnd = APP.with_borrow(|slot| slot.as_ref().unwrap().panes[0].hwnd());
        let paint_dc = PaintDc::begin(hwnd).unwrap();
        let pending = APP.with_borrow_mut(|slot| {
            let app = slot.as_mut().unwrap();
            let icons = &mut app.icons;
            app.panes[0].paint(&app.theme, icons)
        });
        let bb = pending.map(|p| p.finish(&paint_dc));
        end_paint(paint_dc);
        APP.with_borrow_mut(|slot| {
            let p = &mut slot.as_mut().unwrap().panes[0];
            if let Some(bb) = bb {
                p.restore_back_buffer(bb);
            }
            p.last_paint_was_blit
        })
    }

    fn shutdown_main_window(main_win: OwnedWindow) {
        drop(main_win);
        pump_pending_messages();
        let leftover = APP.with_borrow_mut(|slot| slot.take());
        drop(leftover);
        assert_eq!(
            REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed),
            0,
            "a Win32 call made while APP was borrowed re-entered a window procedure"
        );
    }

    #[test]
    fn open_close_panes_and_folders_returns_debug_counters_to_baseline() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir_a = TempDir::create("qx-pane-leak-a", 120);
        let dir_b = TempDir::create("qx-pane-leak-b", 250);
        let path_a = WidePath::from_os_str(dir_a.0.as_os_str()).unwrap();
        let path_b = WidePath::from_os_str(dir_b.0.as_os_str()).unwrap();

        let before = qx_win::LiveCounters::snapshot();

        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Four,
                    paths: vec![
                        path_a.clone(),
                        path_b.clone(),
                        path_a.clone(),
                        path_b.clone(),
                    ],
                    slow_net_ms: 2_000,
                    io_hooks: qx_core::io_pool::IoTestHooks::default(),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            assert!(wait_until(Duration::from_secs(10), || {
                APP.with_borrow(|slot| {
                    slot.as_ref()
                        .is_some_and(|a| a.panes.iter().all(|p| !p.loading))
                })
            }));

            // Verify first-show address bar EDIT never overlaps the right-aligned item-count text
            // (must account for the `WS_VSCROLL` width before any manual resize).
            APP.with_borrow(|slot| {
                let app = slot.as_ref().unwrap();
                for pane in &app.panes {
                    let nav = crate::list_pane::compute_nav_rects(pane.client_w, &app.theme);
                    let mut edit_win_rc = RECT::default();
                    let mut pane_top_left = windows::Win32::Foundation::POINT { x: 0, y: 0 };
                    // SAFETY: Valid owned HWNDs.
                    unsafe {
                        let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(
                            pane.edit_hwnd(),
                            &mut edit_win_rc,
                        );
                        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(
                            pane.hwnd(),
                            &mut pane_top_left,
                        );
                    }
                    let edit_right_in_client = edit_win_rc.right - pane_top_left.x;
                    assert!(
                        edit_right_in_client <= nav.status.left,
                        "address bar overlaps status text on first show: edit_right={edit_right_in_client}, status_left={}",
                        nav.status.left
                    );
                }
            });

            let modes = [
                LayoutMode::Single,
                LayoutMode::TwoSideBySide,
                LayoutMode::TwoStacked,
                LayoutMode::Three,
                LayoutMode::Four,
            ];
            for round in 0..10usize {
                for &mode in &modes {
                    switch_layout(mode);
                    let (target_path, expected_rows) = if round % 2 == 0 {
                        (path_b.clone(), 250usize)
                    } else {
                        (path_a.clone(), 120usize)
                    };
                    navigate_pane(0, target_path, true);

                    assert!(wait_until(Duration::from_secs(5), || {
                        APP.with_borrow(|slot| {
                            slot.as_ref()
                                .and_then(|a| a.panes.first())
                                .is_some_and(|p| !p.loading && p.view().len() == expected_rows)
                        })
                    }));

                    let mut syncs = Vec::new();
                    syncs.push(APP.with_borrow_mut(|slot| {
                        let app = slot.as_mut().unwrap();
                        let p = app.panes.first_mut().unwrap();
                        assert_eq!(p.view().len(), expected_rows, "pane 0 rows did not load");
                        p.on_resize(600, 400, &app.theme)
                    }));
                    assert!(
                        !paint_pane0_for_test(),
                        "initial paint after resize is full"
                    );

                    for (target, label) in [(44, "down"), (22, "up")] {
                        let sync = APP.with_borrow_mut(|slot| {
                            let app = slot.as_mut().unwrap();
                            let p = app.panes.first_mut().unwrap();
                            let sync = p
                                .set_scroll_y(target, &app.theme)
                                .unwrap_or_else(|| panic!("scroll {label} must change scroll_y"));
                            assert_eq!(p.scroll_y(), target);
                            sync
                        });
                        syncs.push(PaneUiSync {
                            scroll: Some(sync),
                            address_rect: None,
                            address_text: None,
                            invalidate: None,
                        });
                        assert!(
                            paint_pane0_for_test(),
                            "scroll {label} must use blit scrolling"
                        );
                    }
                    for s in syncs {
                        s.apply();
                    }
                    pump_pending_messages();
                }
            }

            // Verify `apply_cancelled` ignores superseded generations and clears loading state.
            APP.with_borrow_mut(|slot| {
                let app = slot.as_mut().unwrap();
                let p = app.panes.first_mut().unwrap();
                let cur_gen = p.begin_navigate(path_a.clone(), false);
                assert!(p.loading);
                assert!(
                    p.apply_cancelled(cur_gen.wrapping_sub(1), &app.theme)
                        .is_none()
                );
                assert!(p.loading);
                assert!(p.apply_cancelled(cur_gen, &app.theme).is_some());
                assert!(!p.loading);
                assert!(p.active_tab().error_text.is_some());
            });

            shutdown_main_window(main_win);
        }

        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(
            after.handles(),
            before.handles(),
            "handle leak: {after:?} vs {before:?}"
        );
        assert_eq!(
            after.gdi(),
            before.gdi(),
            "GDI leak: {after:?} vs {before:?}"
        );
        assert_eq!(
            after.user(),
            before.user(),
            "USER leak: {after:?} vs {before:?}"
        );
        assert_eq!(
            after.com(),
            before.com(),
            "COM leak: {after:?} vs {before:?}"
        );
        assert_eq!(
            after.threads, before.threads,
            "thread leak: {after:?} vs {before:?}"
        );
        assert_eq!(after.watch_slots, before.watch_slots);
        assert_eq!(after.watch_pending_reads, before.watch_pending_reads);
    }

    #[test]
    fn tabs_address_bar_history_keyboard_type_to_find_and_long_paths_work_end_to_end() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = TempDir::create("qx-nav-e2e", 0);
        let sub_alpha = root.0.join("alpha_folder");
        let sub_beta = root.0.join("beta_folder");
        std::fs::create_dir(&sub_alpha).unwrap();
        std::fs::create_dir(&sub_beta).unwrap();
        let _ = std::fs::File::create_new(root.0.join("readme.txt")).unwrap();
        let _ = std::fs::File::create_new(sub_alpha.join("inside_a.txt")).unwrap();
        let _ = std::fs::File::create_new(sub_beta.join("inside_b.txt")).unwrap();

        // Create a real > 280 character deep folder path using extended `\\?\` prefix.
        let mut long_rel = root.0.clone();
        let seg = "long_nested_directory_segment_1234567890";
        for _ in 0..7 {
            long_rel.push(seg);
        }
        let long_str = long_rel.to_string_lossy().into_owned();
        assert!(
            long_str.len() > 280,
            "expected >280 char path: {}",
            long_str.len()
        );
        let long_ext = format!("\\\\?\\{long_str}");
        std::fs::create_dir_all(&long_ext).unwrap();
        let _ = std::fs::File::create_new(format!("{long_ext}\\deep_file.txt")).unwrap();

        let root_path = WidePath::from_os_str(root.0.as_os_str()).unwrap();
        let alpha_path = WidePath::from_os_str(sub_alpha.as_os_str()).unwrap();
        let beta_path = WidePath::from_os_str(sub_beta.as_os_str()).unwrap();
        let long_path = WidePath::from_str_path(&long_str).unwrap();

        let before = qx_win::LiveCounters::snapshot();
        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::TwoSideBySide,
                    paths: vec![root_path.clone(), beta_path.clone()],
                    slow_net_ms: 2_000,
                    io_hooks: qx_core::io_pool::IoTestHooks::default(),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|slot| {
                    slot.as_ref()
                        .is_some_and(|a| a.panes.iter().all(|p| !p.loading))
                })
            }));

            // 1. Address bar navigation to a >280-char long path (without `\\?\`).
            let pane0_id = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].id);
            let typed_long: Vec<u16> = long_str.encode_utf16().collect();
            submit_address_bar_for_pane_id(pane0_id, &typed_long);
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    !p.loading && p.path() == &long_path && p.view().len() == 1
                })
            }));

            // 2. Back -> root, Forward -> long_path, Back -> root.
            go_back(0);
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    !p.loading && p.path() == &root_path && p.view().len() == 4
                })
            }));
            go_forward(0);
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    !p.loading && p.path() == &long_path && p.view().len() == 1
                })
            }));
            go_back(0);
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    !p.loading && p.path() == &root_path
                })
            }));

            // 3. Type-to-find via WM_CHAR selects "alpha_folder" and Enter enters it.
            let pane0_hwnd = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].hwnd());
            // SAFETY: Valid child HWND.
            unsafe {
                let _ = SendMessageW(
                    pane0_hwnd,
                    WM_CHAR,
                    Some(WPARAM(b'a' as usize)),
                    Some(LPARAM(0)),
                );
                let _ = SendMessageW(
                    pane0_hwnd,
                    WM_CHAR,
                    Some(WPARAM(b'l' as usize)),
                    Some(LPARAM(0)),
                );
            }
            let selected_name = APP.with_borrow(|s| {
                let p = &s.as_ref().unwrap().panes[0];
                let r = p.selected_row()?;
                let idx = p.view().entry_index(r)?;
                Some(String::from_utf16_lossy(
                    p.listing().name_utf16(p.listing().get(idx)?),
                ))
            });
            assert_eq!(selected_name.as_deref(), Some("alpha_folder"));

            // Enter navigates into alpha_folder.
            unsafe {
                let _ = SendMessageW(
                    pane0_hwnd,
                    WM_KEYDOWN,
                    Some(WPARAM(VK_RETURN.0 as usize)),
                    Some(LPARAM(0)),
                );
            }
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    !p.loading && p.path() == &alpha_path && p.view().len() == 1
                })
            }));

            // Backspace goes Up to root_path.
            unsafe {
                let _ = SendMessageW(
                    pane0_hwnd,
                    WM_KEYDOWN,
                    Some(WPARAM(VK_BACK.0 as usize)),
                    Some(LPARAM(0)),
                );
            }
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    !p.loading && p.path() == &root_path
                })
            }));

            // 4. Tabs open/switch/close per pane & pane switching.
            open_tab_in_pane(0, Some(beta_path.clone()));
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    p.tabs.len() == 2 && p.tabs.active_index() == 1 && !p.loading
                })
            }));
            cycle_tab_in_pane(0, true);
            assert_eq!(
                APP.with_borrow(|s| s.as_ref().unwrap().panes[0].tabs.active_index()),
                0
            );
            close_tab_in_pane(0, 1);
            assert_eq!(
                APP.with_borrow(|s| s.as_ref().unwrap().panes[0].tabs.len()),
                1
            );

            // Switch active pane with Tab command.
            dispatch_command(CMD_NEXT_PANE);
            assert_eq!(APP.with_borrow(|s| s.as_ref().unwrap().active_pane), 1);
            dispatch_command(CMD_NEXT_PANE);
            assert_eq!(APP.with_borrow(|s| s.as_ref().unwrap().active_pane), 0);

            // 5. Change watching updates pane 0 live when files are added, renamed, and removed.
            std::thread::sleep(Duration::from_millis(50));
            let watched_a = root.0.join("live_added.txt");
            let watched_b = root.0.join("live_renamed.txt");
            let _ = std::fs::File::create_new(&watched_a).unwrap();
            assert!(
                wait_until(Duration::from_secs(3), || {
                    APP.with_borrow(|s| {
                        let p = &s.as_ref().unwrap().panes[0];
                        let w: Vec<u16> = "live_added.txt".encode_utf16().collect();
                        p.listing().find_index_by_name(&w).is_some()
                    })
                }),
                "watcher must add live_added.txt to pane 0"
            );

            std::fs::rename(&watched_a, &watched_b).unwrap();
            assert!(
                wait_until(Duration::from_secs(3), || {
                    APP.with_borrow(|s| {
                        let p = &s.as_ref().unwrap().panes[0];
                        let old_w: Vec<u16> = "live_added.txt".encode_utf16().collect();
                        let new_w: Vec<u16> = "live_renamed.txt".encode_utf16().collect();
                        p.listing().find_index_by_name(&old_w).is_none()
                            && p.listing().find_index_by_name(&new_w).is_some()
                    })
                }),
                "watcher must reflect rename live_added.txt -> live_renamed.txt"
            );

            std::fs::remove_file(&watched_b).unwrap();
            assert!(
                wait_until(Duration::from_secs(3), || {
                    APP.with_borrow(|s| {
                        let p = &s.as_ref().unwrap().panes[0];
                        let new_w: Vec<u16> = "live_renamed.txt".encode_utf16().collect();
                        p.listing().find_index_by_name(&new_w).is_none()
                    })
                }),
                "watcher must remove live_renamed.txt from pane 0"
            );

            shutdown_main_window(main_win);
        }

        // Remove deep folder using extended path before `TempDir::drop`.
        let _ = std::fs::remove_dir_all(format!("\\\\?\\{}", root.0.display()));

        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.handles(), before.handles());
        assert_eq!(after.gdi(), before.gdi());
        assert_eq!(after.user(), before.user());
        assert_eq!(after.threads, before.threads);
        assert_eq!(after.watch_slots, before.watch_slots);
        assert_eq!(after.watch_pending_reads, before.watch_pending_reads);
    }

    /// §2.4 acceptance test: opens and closes 1,000 tabs while a helper thread continuously
    /// creates, renames, and deletes files in the watched folder, asserting handles, GDI/USER
    /// objects, threads, watch slots, and pending reads return to baseline.
    #[test]
    fn open_close_1000_tabs_while_files_change_returns_resources_to_baseline() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::create("qx-1000-tabs", 10);
        let path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();

        // Warm up windowing/OS subsystems once so baseline reflects steady state.
        {
            let warm = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path.clone()],
                    slow_net_ms: 2_000,
                    io_hooks: qx_core::io_pool::IoTestHooks::default(),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            let _ = wait_until(Duration::from_secs(3), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
            });
            shutdown_main_window(warm);
        }

        let before = qx_win::LiveCounters::snapshot();
        let (gdi_before, user_before) = qx_win::metrics::current_process_gui_counts();
        let handles_before = qx_win::metrics::current_process_handle_count().unwrap();
        let priv_before = qx_win::metrics::current_process_private_bytes().unwrap();
        let threads_before = qx_win::metrics::count_process_threads(std::process::id()).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let dir_bg = dir.0.clone();
        let churn = qx_win::OwnedThread::spawn("qx-tab-churn", move || {
            let mut seq = 0u64;
            while !stop_bg.load(Ordering::Acquire) {
                let a = dir_bg.join(format!("c_{seq}.tmp"));
                let b = dir_bg.join(format!("c_{seq}_r.tmp"));
                if std::fs::File::create(&a).is_ok() {
                    let _ = std::fs::rename(&a, &b);
                    let _ = std::fs::remove_file(&b);
                }
                seq = seq.wrapping_add(1);
            }
        })
        .unwrap();

        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::TwoSideBySide,
                    paths: vec![path.clone(), path.clone()],
                    slow_net_ms: 2_000,
                    io_hooks: qx_core::io_pool::IoTestHooks::default(),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            for i in 0..1_000usize {
                let pane_idx = i & 1;
                open_tab_in_pane(pane_idx, Some(path.clone()));
                if i % 25 == 0 {
                    pump_pending_messages();
                }
                let active_tab =
                    APP.with_borrow(|s| s.as_ref().unwrap().panes[pane_idx].tabs.active_index());
                close_tab_in_pane(pane_idx, active_tab);
                if i % 50 == 0 {
                    pump_pending_messages();
                }
            }
            pump_pending_messages();
            shutdown_main_window(main_win);
        }

        stop.store(true, Ordering::Release);
        churn.join().unwrap();

        let after = qx_win::LiveCounters::snapshot();
        let (gdi_after, user_after) = qx_win::metrics::current_process_gui_counts();
        let handles_after = qx_win::metrics::current_process_handle_count().unwrap();
        let priv_after = qx_win::metrics::current_process_private_bytes().unwrap();
        let threads_after = qx_win::metrics::count_process_threads(std::process::id()).unwrap();

        assert_eq!(after.watch_slots, before.watch_slots);
        assert_eq!(after.watch_pending_reads, before.watch_pending_reads);
        assert_eq!(after.handles(), before.handles());
        assert_eq!(after.gdi(), before.gdi());
        assert_eq!(after.user(), before.user());
        assert_eq!(after.threads, before.threads);
        assert!(
            gdi_after <= gdi_before + 2,
            "OS GDI leak after 1,000 tabs: before={gdi_before}, after={gdi_after}"
        );
        assert!(
            user_after <= user_before + 2,
            "OS USER leak after 1,000 tabs: before={user_before}, after={user_after}"
        );
        assert!(
            handles_after <= handles_before + 6,
            "OS handle leak after 1,000 tabs: before={handles_before}, after={handles_after}"
        );
        assert!(
            priv_after <= priv_before + 2 * 1024 * 1024,
            "private bytes leak after 1,000 tabs: before={priv_before}, after={priv_after}"
        );
        assert!(
            threads_after <= threads_before + 2,
            "OS thread leak after 1,000 tabs: before={threads_before}, after={threads_after}"
        );
    }

    /// Carry-over #2 & §2.2 end-to-end test:
    /// 1. Pane 0 opens a genuinely stalled UNC path (real blocking kernel pipe `ReadFile`).
    /// 2. Slow-network timer fires and displays `"Connecting to \\stalled-e2e..."` + Cancel button.
    /// 3. Pane 1 loads a local folder immediately while Pane 0 is stalled.
    /// 4. Switching the SAME stalled Pane 0 to a local folder succeeds immediately (old network
    ///    kernel read cancelled via `CancelSynchronousIo`).
    /// 5. Navigating Pane 0 onto an UNINTERRUPTIBLE stalled UNC path and closing the app completes
    ///    within bounded shutdown (< 1.5 s) without hanging!
    #[test]
    fn stalled_unc_end_to_end_switch_to_local_and_bounded_exit() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let local_a = TempDir::create("qx-stall-local-a", 12);
        let local_b = TempDir::create("qx-stall-local-b", 24);
        let path_a = WidePath::from_os_str(local_a.0.as_os_str()).unwrap();
        let path_b = WidePath::from_os_str(local_b.0.as_os_str()).unwrap();
        let unc_interruptible = WidePath::from_str_path("\\\\stalled-e2e\\share").unwrap();
        let unc_uninterruptible = WidePath::from_str_path("\\\\dead-e2e\\share").unwrap();

        let pipe_entered = Arc::new(Barrier::new(2));
        let pipe_entered_h = Arc::clone(&pipe_entered);
        let dead_entered = Arc::new(Barrier::new(2));
        let dead_entered_h = Arc::clone(&dead_entered);
        let release_dead = Arc::new((Mutex::new(false), Condvar::new()));
        let release_dead_h = Arc::clone(&release_dead);

        let key_int = unc_interruptible.network_server_key().unwrap();
        let key_dead = unc_uninterruptible.network_server_key().unwrap();

        let hook: qx_core::io_pool::OpenHook = Arc::new(move |path, _cancel| {
            let k = path.network_server_key();
            if k.as_deref() == Some(key_int.as_slice()) {
                let (r, _w) = qx_win::handle::create_blocking_pipe().unwrap();
                pipe_entered_h.wait();
                // Real blocking kernel read; only `CancelSynchronousIo` aborts it.
                return Some(Err(r.read_one_byte().unwrap_err()));
            }
            if k.as_deref() == Some(key_dead.as_slice()) {
                dead_entered_h.wait();
                let (lock, cvar) = &*release_dead_h;
                let mut done = lock.lock().unwrap();
                while !*done {
                    done = cvar.wait(done).unwrap();
                }
                return Some(Err(WinError(995)));
            }
            None
        });

        let before = qx_win::LiveCounters::snapshot();

        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::TwoSideBySide,
                    paths: vec![path_a.clone(), path_a.clone()],
                    slow_net_ms: 80,
                    io_hooks: qx_core::io_pool::IoTestHooks {
                        open_hook: Some(hook),
                        ..qx_core::io_pool::IoTestHooks::default()
                    },
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| a.panes.iter().all(|p| !p.loading))
                })
            }));

            // 1. Navigate Pane 0 to stalled UNC path -> enters real blocking ReadFile.
            navigate_pane(0, unc_interruptible.clone(), true);
            pipe_entered.wait();

            // 2. Slow-network one-shot timer fires -> slow_connecting banner + Cancel button appear
            //    and timer is dropped (0 idle timers!).
            assert!(
                wait_until(Duration::from_secs(2), || {
                    APP.with_borrow(|s| {
                        let p = &s.as_ref().unwrap().panes[0];
                        p.slow_connecting && p.slow_timer.is_none()
                    })
                }),
                "slow-network banner must appear after threshold and drop its one-shot timer"
            );

            // 3. While Pane 0 is stalled, Pane 1 switches to local_b immediately!
            navigate_pane(1, path_b.clone(), true);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    APP.with_borrow(|s| {
                        let p = &s.as_ref().unwrap().panes[1];
                        !p.loading && p.view().len() == 24
                    })
                }),
                "other pane must load local folder immediately while Pane 0 is stalled"
            );

            // 4. Switching the SAME stalled Pane 0 back to a local folder succeeds immediately!
            let t_switch = Instant::now();
            navigate_pane(0, path_b.clone(), true);
            assert!(
                wait_until(Duration::from_secs(2), || {
                    APP.with_borrow(|s| {
                        let p = &s.as_ref().unwrap().panes[0];
                        !p.loading && !p.slow_connecting && p.view().len() == 24
                    })
                }),
                "switching the same stalled pane to a local folder must succeed immediately"
            );
            assert!(
                t_switch.elapsed() < Duration::from_secs(2),
                "local switch took too long: {:?}",
                t_switch.elapsed()
            );

            // 5. Stall Pane 0 on an UNINTERRUPTIBLE UNC path and close the app -> bounded exit!
            navigate_pane(0, unc_uninterruptible, true);
            dead_entered.wait();

            let t_close = Instant::now();
            let watchdog = qx_win::test_watchdog::Watchdog::arm(
                "app close with a stalled UNC load",
                Duration::from_secs(5),
            );
            shutdown_main_window(main_win);
            watchdog.disarm();
            let close_elapsed = t_close.elapsed();
            assert!(
                close_elapsed < Duration::from_millis(1500),
                "closing app while stalled must finish within bounded shutdown, took {close_elapsed:?}"
            );
        }

        // Release the detached simulated dead thread so debug counters return cleanly.
        {
            let (lock, cvar) = &*release_dead;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let now = qx_win::LiveCounters::snapshot();
            if now.threads == before.threads && now.handles() == before.handles() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.watch_slots, before.watch_slots);
        assert_eq!(after.watch_pending_reads, before.watch_pending_reads);
        assert_eq!(after.gdi(), before.gdi());
        assert_eq!(after.user(), before.user());
        assert_eq!(after.threads, before.threads);
        assert_eq!(after.handles(), before.handles());
    }

    /// Fix 3 + Fix 4 deterministic test (ZERO sleeps!):
    /// 1. Watch is armed BEFORE baseline enumeration starts.
    /// 2. `batch_hook` pauses enumeration via a `Barrier` right after reading the pre-change rows
    ///    (before `LoadEvent::Complete` is emitted).
    /// 3. While paused, the test creates `added_mid_enum.txt`, deletes `deleted_mid_enum.txt`, and
    ///    performs a case-only rename `Report.txt` -> `REPORT.txt`.
    /// 4. Test waits until the watcher event arrives while `pane.loading == true` and buffers in
    ///    `pending_watch_names`, then releases the enumeration barrier so stale `Complete` arrives.
    /// 5. Asserts the EXACT final visible rows in `pane.listing()` / `pane.view()` match disk:
    ///    `added_mid_enum.txt` present, `deleted_mid_enum.txt` absent, `"REPORT.txt"` exact case!
    #[test]
    fn watch_before_enum_reconciles_mid_enum_changes_and_case_only_rename_deterministically() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::create("qx-reconcile", 0);
        let _ = std::fs::File::create_new(dir.0.join("deleted_mid_enum.txt")).unwrap();
        let _ = std::fs::File::create_new(dir.0.join("Report.txt")).unwrap();
        let _ = std::fs::File::create_new(dir.0.join("stay.txt")).unwrap();
        let dir_path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();

        let enum_paused = Arc::new(Barrier::new(2));
        let enum_resume = Arc::new(Barrier::new(2));
        let paused_h = Arc::clone(&enum_paused);
        let resume_h = Arc::clone(&enum_resume);
        let paused_once = Arc::new(AtomicBool::new(false));
        let batch_hook: qx_core::io_pool::BatchHook = Arc::new(move |pane_id, generation| {
            if pane_id == 1 && generation == 1 && !paused_once.swap(true, Ordering::AcqRel) {
                paused_h.wait();
                resume_h.wait();
            }
        });

        let before = qx_win::LiveCounters::snapshot();
        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![dir_path],
                    slow_net_ms: 2_000,
                    io_hooks: qx_core::io_pool::IoTestHooks {
                        batch_hook: Some(batch_hook),
                        ..qx_core::io_pool::IoTestHooks::default()
                    },
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            // Wait deterministically for batch 1 to finish (watch was ALREADY armed before enum!).
            enum_paused.wait();

            // Mutate directory while enumeration is paused before `Complete`!
            let _ = std::fs::File::create_new(dir.0.join("added_mid_enum.txt")).unwrap();
            std::fs::remove_file(dir.0.join("deleted_mid_enum.txt")).unwrap();
            std::fs::rename(dir.0.join("Report.txt"), dir.0.join("REPORT.txt")).unwrap();

            // Pump until the watcher's debounced event arrives while `pane.loading == true`.
            assert!(
                wait_until(Duration::from_secs(3), || {
                    APP.with_borrow(|s| {
                        let p = &s.as_ref().unwrap().panes[0];
                        p.loading
                            && (p.pending_watch_full_refresh || p.pending_watch_names.len() >= 3)
                    })
                }),
                "watcher must capture mid-enumeration changes and buffer them while loading"
            );

            // Release enumeration so stale pre-change `Complete` arrives and reconciles!
            enum_resume.wait();

            // Verify final visible rows reconcile to exact on-disk state and exact casing!
            assert!(
                wait_until(Duration::from_secs(3), || {
                    APP.with_borrow(|s| {
                        let p = &s.as_ref().unwrap().panes[0];
                        if p.loading {
                            return false;
                        }
                        let mut visible_names: Vec<String> = (0..p.view().len())
                            .filter_map(|row| {
                                let idx = p.view().entry_index(row)?;
                                let e = p.listing().get(idx)?;
                                Some(String::from_utf16_lossy(p.listing().name_utf16(e)))
                            })
                            .collect();
                        visible_names.sort();
                        visible_names == vec!["REPORT.txt", "added_mid_enum.txt", "stay.txt"]
                    })
                }),
                "final visible rows must include added_mid_enum.txt, exclude deleted_mid_enum.txt, and show exact REPORT.txt spelling"
            );

            shutdown_main_window(main_win);
        }

        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.watch_slots, before.watch_slots);
        assert_eq!(after.watch_pending_reads, before.watch_pending_reads);
        assert_eq!(after.handles(), before.handles());
        assert_eq!(after.threads, before.threads);
    }

    /// Fix 2 end-to-end test: a local-letter path whose watch open stalls (simulating a local
    /// directory junction pointing to an unavailable SMB share) must neither block healthy panes
    /// nor hang app exit past bounded shutdown.
    #[test]
    fn stalled_local_watch_open_exits_within_bounded_shutdown() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let healthy = TempDir::create("qx-watch-ok", 6);
        let junction_sim = TempDir::create("qx-watch-junction", 2);
        let healthy_path = WidePath::from_os_str(healthy.0.as_os_str()).unwrap();
        let junction_path = WidePath::from_os_str(junction_sim.0.as_os_str()).unwrap();

        let entered = Arc::new(Barrier::new(2));
        let entered_h = Arc::clone(&entered);
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let release_h = Arc::clone(&release);
        let j_match = junction_path.clone();

        let watch_hook: qx_core::watcher::WatchOpenHook = Arc::new(move |p| {
            if *p == j_match {
                entered_h.wait();
                let (lock, cvar) = &*release_h;
                let mut done = lock.lock().unwrap();
                while !*done {
                    done = cvar.wait(done).unwrap();
                }
                return Some(Err(WinError(995)));
            }
            None
        });

        let before = qx_win::LiveCounters::snapshot();
        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::TwoSideBySide,
                    paths: vec![junction_path, healthy_path],
                    slow_net_ms: 2_000,
                    io_hooks: qx_core::io_pool::IoTestHooks {
                        watch_open_hook: Some(watch_hook),
                        ..qx_core::io_pool::IoTestHooks::default()
                    },
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            entered.wait();

            // Healthy pane 1 loads AND watches live while pane 0's local watch open is stalled!
            assert!(wait_until(Duration::from_secs(3), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[1];
                    !p.loading && p.view().len() == 6 && p.watch.is_some()
                })
            }));
            let _ = std::fs::File::create_new(healthy.0.join("live_ok.txt")).unwrap();
            assert!(wait_until(Duration::from_secs(3), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[1];
                    let w: Vec<u16> = "live_ok.txt".encode_utf16().collect();
                    p.listing().find_index_by_name(&w).is_some()
                })
            }));

            // Closing the app while pane 0's watch open is stalled finishes within bounded time!
            let t0 = Instant::now();
            let watchdog = qx_win::test_watchdog::Watchdog::arm(
                "app close with a stalled watch open",
                Duration::from_secs(5),
            );
            shutdown_main_window(main_win);
            watchdog.disarm();
            let elapsed = t0.elapsed();
            assert!(
                elapsed < Duration::from_millis(1500),
                "app shutdown hung on stalled local watch open: {elapsed:?}"
            );
        }

        // Release simulated stuck worker so debug counters return cleanly.
        {
            let (lock, cvar) = &*release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let now = qx_win::LiveCounters::snapshot();
            if now.threads == before.threads && now.handles() == before.handles() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.watch_slots, before.watch_slots);
        assert_eq!(after.watch_pending_reads, before.watch_pending_reads);
        assert_eq!(after.handles(), before.handles());
        assert_eq!(after.threads, before.threads);
    }

    /// Fix 6 end-to-end test: when both `sibling` and `sibling ` (trailing space) exist, opening
    /// `\\?\...\sibling ` keeps the `\\?\` prefix in the address bar EDIT control, and resubmitting
    /// that exact shown text opens `sibling ` (NOT `sibling`).
    #[test]
    fn verbatim_trailing_space_folder_round_trips_through_address_bar() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = TempDir::create("qx-verbatim-rt", 0);
        let normal_dir = root.0.join("sibling");
        let space_ext_str = format!("\\\\?\\{}\\sibling ", root.0.display());
        std::fs::create_dir(&normal_dir).unwrap();
        std::fs::create_dir(&space_ext_str).unwrap();
        let _ = std::fs::File::create_new(normal_dir.join("from_normal.txt")).unwrap();
        let _ = std::fs::File::create_new(format!("{space_ext_str}\\from_space.txt")).unwrap();

        let root_path = WidePath::from_os_str(root.0.as_os_str()).unwrap();
        let space_path = WidePath::from_str_path(&space_ext_str).unwrap();

        let before = qx_win::LiveCounters::snapshot();
        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![root_path],
                    slow_net_ms: 2_000,
                    io_hooks: qx_core::io_pool::IoTestHooks::default(),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            assert!(wait_until(Duration::from_secs(3), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
            }));

            // Open the trailing-space folder via verbatim `\\?\` path.
            navigate_pane(0, space_path.clone(), true);
            assert!(wait_until(Duration::from_secs(3), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    let expected: Vec<u16> = "from_space.txt".encode_utf16().collect();
                    !p.loading
                        && p.path() == &space_path
                        && p.listing().find_index_by_name(&expected).is_some()
                })
            }));

            // Read the EXACT text displayed in the Win32 EDIT address bar.
            let (pane0_id, edit_hwnd) = APP.with_borrow(|s| {
                let p = &s.as_ref().unwrap().panes[0];
                (p.id, p.edit_hwnd())
            });
            let shown_utf16 = get_window_text_utf16(edit_hwnd);
            let shown_str = String::from_utf16_lossy(&shown_utf16);
            assert!(
                shown_str.starts_with("\\\\?\\") && shown_str.ends_with("sibling "),
                "address bar must keep verbatim prefix for trailing-space folder, got '{shown_str}'"
            );

            // Resubmit the exact shown address bar text and verify it opens `sibling ` (NOT `sibling`)!
            submit_address_bar_for_pane_id(pane0_id, &shown_utf16);
            assert!(wait_until(Duration::from_secs(3), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    let expected_space: Vec<u16> = "from_space.txt".encode_utf16().collect();
                    let wrong_normal: Vec<u16> = "from_normal.txt".encode_utf16().collect();
                    !p.loading
                        && p.path() == &space_path
                        && p.listing().find_index_by_name(&expected_space).is_some()
                        && p.listing().find_index_by_name(&wrong_normal).is_none()
                })
            }));

            // Fix 5 (round 2): superscript DOS device name (`COM¹`, U+00B9) must keep `\\?\` and
            // round-trip back to the exact `COM¹` directory instead of resolving to a serial port.
            let com1_ext_str = format!("\\\\?\\{}\\COM\u{00B9}", root.0.display());
            std::fs::create_dir(&com1_ext_str).unwrap();
            let _ = std::fs::File::create_new(format!("{com1_ext_str}\\from_com1.txt")).unwrap();
            let com1_path = WidePath::from_str_path(&com1_ext_str).unwrap();
            navigate_pane(0, com1_path.clone(), true);
            assert!(wait_until(Duration::from_secs(3), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    let expected: Vec<u16> = "from_com1.txt".encode_utf16().collect();
                    !p.loading
                        && p.path() == &com1_path
                        && p.listing().find_index_by_name(&expected).is_some()
                })
            }));
            let shown_com1_utf16 = get_window_text_utf16(edit_hwnd);
            let shown_com1_str = String::from_utf16_lossy(&shown_com1_utf16);
            assert!(
                shown_com1_str.starts_with("\\\\?\\") && shown_com1_str.ends_with("COM\u{00B9}"),
                "address bar must keep verbatim prefix for COM¹ folder, got '{shown_com1_str}'"
            );
            submit_address_bar_for_pane_id(pane0_id, &shown_com1_utf16);
            assert!(wait_until(Duration::from_secs(3), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    let expected: Vec<u16> = "from_com1.txt".encode_utf16().collect();
                    !p.loading
                        && p.path() == &com1_path
                        && p.listing().find_index_by_name(&expected).is_some()
                })
            }));

            // Fix 5 (round 2): Volume GUID path (`\\?\Volume{GUID}\docs`) must keep `\\?\` in the
            // address bar and round-trip back to the exact same verbatim `WidePath` (NOT relative
            // to the current working directory).
            let vol_str = "\\\\?\\Volume{12345678-1234-1234-1234-123456789abc}\\docs";
            let vol_path = WidePath::from_str_path(vol_str).unwrap();
            navigate_pane(0, vol_path.clone(), true);
            assert!(wait_until(Duration::from_secs(3), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    !p.loading && p.path() == &vol_path
                })
            }));
            let shown_vol_utf16 = get_window_text_utf16(edit_hwnd);
            let shown_vol_str = String::from_utf16_lossy(&shown_vol_utf16);
            assert_eq!(
                shown_vol_str, vol_str,
                "address bar must preserve `\\\\?\\` on volume GUID paths"
            );
            submit_address_bar_for_pane_id(pane0_id, &shown_vol_utf16);
            assert!(wait_until(Duration::from_secs(3), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    !p.loading && p.path() == &vol_path
                })
            }));

            shutdown_main_window(main_win);
            let _ = std::fs::remove_dir_all(&com1_ext_str);
        }

        // Clean up trailing-space folder via extended path before TempDir drops.
        let _ = std::fs::remove_dir_all(&space_ext_str);
        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.watch_slots, before.watch_slots);
        assert_eq!(after.watch_pending_reads, before.watch_pending_reads);
        assert_eq!(after.handles(), before.handles());
        assert_eq!(after.threads, before.threads);
    }

    /// Fix 3 (round 2): Deterministic zero-sleep test verifying BOTH:
    /// 1. Watcher delta serialization: while Delta #1 is paused right AFTER statting `victim.txt`
    ///    as present (`Some`), deleting `victim.txt` buffers in `pending_watch_names` while
    ///    `delta_in_flight == true`, then runs serialized Delta #2 after Delta #1 so `victim.txt`
    ///    ends deleted.
    /// 2. Out-of-order `delta_seq` rejection: when an older `DeltaStat` job (`seq_old`, carrying
    ///    `Some(stat)` for `victim2.txt`) is paused on worker 0 while a newer deletion (`seq_new`,
    ///    carrying `None`) completes FIRST on the burst worker and deletes `victim2.txt`, releasing
    ///    `seq_old` afterwards MUST drop the stale delta and keep `victim2.txt` deleted!
    #[test]
    fn older_delta_cannot_restore_deleted_row() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::create("qx-delta-order", 0);
        let victim1 = dir.0.join("victim1.txt");
        let victim2 = dir.0.join("victim2.txt");
        let keep = dir.0.join("keep.txt");
        std::fs::write(&victim1, b"v1").unwrap();
        std::fs::write(&victim2, b"v2").unwrap();
        std::fs::write(&keep, b"ok").unwrap();
        let dir_path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();

        let d1_seq_target = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let d1_seq_target_h = Arc::clone(&d1_seq_target);
        let d1_entered = Arc::new(Barrier::new(2));
        let d1_release = Arc::new(Barrier::new(2));
        let d1_entered_h = Arc::clone(&d1_entered);
        let d1_release_h = Arc::clone(&d1_release);

        let old_seq_target = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let old_seq_target_h = Arc::clone(&old_seq_target);
        let d_old_entered = Arc::new(Barrier::new(2));
        let d_old_release = Arc::new(Barrier::new(2));
        let d_old_entered_h = Arc::clone(&d_old_entered);
        let d_old_release_h = Arc::clone(&d_old_release);

        let delta_stat_hook: qx_core::io_pool::DeltaStatHook =
            Arc::new(move |pane_id, _generation, delta_seq| {
                if pane_id != 1 {
                    return;
                }
                let t1 = d1_seq_target_h.load(Ordering::Acquire);
                if t1 != 0 && delta_seq == t1 {
                    d1_entered_h.wait();
                    d1_release_h.wait();
                    return;
                }
                let t2 = old_seq_target_h.load(Ordering::Acquire);
                if t2 != 0 && delta_seq == t2 {
                    d_old_entered_h.wait();
                    d_old_release_h.wait();
                }
            });

        let before = qx_win::LiveCounters::snapshot();
        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![dir_path.clone()],
                    slow_net_ms: 2_000,
                    io_hooks: qx_core::io_pool::IoTestHooks {
                        delta_stat_hook: Some(delta_stat_hook),
                        ..qx_core::io_pool::IoTestHooks::default()
                    },
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            assert!(wait_until(Duration::from_secs(3), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    !p.loading && p.watch.is_some() && p.listing().len() == 3
                })
            }));

            // Part 1: Trigger Delta #1 by modifying `victim1.txt`, pausing Delta #1 AFTER it has
            // already statted `victim1.txt` as `Some(stat)`.
            let next_delta_seq =
                APP.with_borrow(|s| s.as_ref().unwrap().panes[0].delta_seq.wrapping_add(1));
            d1_seq_target.store(next_delta_seq, Ordering::Release);
            std::fs::write(&victim1, b"v1-modified").unwrap();
            // Pump until `drain_watch_events` dispatches Delta #1 and worker hits `d1_entered`.
            let d1_dispatched = wait_until(Duration::from_secs(3), || {
                APP.with_borrow(|s| s.as_ref().unwrap().panes[0].delta_in_flight)
            });
            assert!(d1_dispatched, "watcher must dispatch serialized Delta #1");
            d1_entered.wait();

            // Delete `victim1.txt` while Delta #1 is still in flight; watcher must buffer it in
            // `pending_watch_names` rather than racing a second concurrent delta.
            std::fs::remove_file(&victim1).unwrap();
            let buffered = wait_until(Duration::from_secs(3), || {
                APP.with_borrow(|s| {
                    let p = &s.as_ref().unwrap().panes[0];
                    p.delta_in_flight
                        && p.pending_watch_names
                            .iter()
                            .any(|n| String::from_utf16_lossy(n) == "victim1.txt")
                })
            });
            assert!(
                buffered,
                "delete arriving during in-flight delta must buffer until Delta #1 finishes"
            );

            // Release Delta #1; serialized Delta #2 must run next and leave `victim1.txt` deleted.
            d1_release.wait();
            let v1_w: Vec<u16> = "victim1.txt".encode_utf16().collect();
            let keep_w: Vec<u16> = "keep.txt".encode_utf16().collect();
            assert!(
                wait_until(Duration::from_secs(3), || {
                    APP.with_borrow(|s| {
                        let p = &s.as_ref().unwrap().panes[0];
                        !p.delta_in_flight
                            && p.pending_watch_names.is_empty()
                            && p.listing().find_index_by_name(&v1_w).is_none()
                            && p.listing().find_index_by_name(&keep_w).is_some()
                    })
                }),
                "serialized follow-up delta must remove victim1.txt"
            );

            // Part 2: Force a real out-of-order completion on `IoPool` where a newer deletion
            // (`seq_new`) completes strictly BEFORE an older delta batch (`seq_old`, holding
            // `Some(stat)` for `victim2.txt`) finishes.
            // Drop the watch first so unrelated watcher deltas don't perturb `delta_seq`.
            let (pane_id, generation, seq_old, path) = APP.with_borrow_mut(|s| {
                let p = &mut s.as_mut().unwrap().panes[0];
                p.watch = None;
                let seq_old = p.begin_delta();
                (p.id, p.generation, seq_old, p.path().clone())
            });
            old_seq_target.store(seq_old, Ordering::Release);

            let v2_w: Vec<u16> = "victim2.txt".encode_utf16().collect();
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                let _tok = app.io_pool.submit_delta(
                    pane_id,
                    generation,
                    seq_old,
                    path.clone(),
                    vec![v2_w.clone()],
                );
            });
            // Wait deterministically until worker 0 has statted `victim2.txt` as `Some` and paused.
            d_old_entered.wait();

            // Delete `victim2.txt` on disk and submit newer deletion `seq_new` while `seq_old` is
            // STILL paused; burst worker completes `seq_new` FIRST and removes `victim2.txt`.
            std::fs::remove_file(&victim2).unwrap();
            let seq_new = APP.with_borrow_mut(|s| {
                let app = s.as_mut().unwrap();
                let seq_new = app.panes[0].begin_delta();
                let _tok = app.io_pool.submit_delta(
                    pane_id,
                    generation,
                    seq_new,
                    path.clone(),
                    vec![v2_w.clone()],
                );
                seq_new
            });
            assert!(seq_new > seq_old);

            assert!(
                wait_until(Duration::from_secs(3), || {
                    APP.with_borrow(|s| {
                        let p = &s.as_ref().unwrap().panes[0];
                        !p.delta_in_flight && p.listing().find_index_by_name(&v2_w).is_none()
                    })
                }),
                "newer deletion (seq_new) must complete while older delta (seq_old) is paused"
            );

            // Now release the older `seq_old` batch (which holds `Some(stat)` for `victim2.txt`)
            // and wait deterministically until `apply_delta` receives and drops it!
            d_old_release.wait();
            assert!(
                wait_until(Duration::from_secs(3), || {
                    APP.with_borrow(|s| s.as_ref().unwrap().panes[0].dropped_stale_deltas >= 1)
                }),
                "older delta batch must arrive and be rejected by delta_seq guard"
            );
            APP.with_borrow(|s| {
                let p = &s.as_ref().unwrap().panes[0];
                assert!(
                    p.listing().find_index_by_name(&v2_w).is_none(),
                    "older delta batch must NEVER restore deleted row victim2.txt"
                );
                assert!(
                    p.listing().find_index_by_name(&keep_w).is_some(),
                    "unrelated keep.txt must remain listed"
                );
            });

            shutdown_main_window(main_win);
        }

        let after = qx_win::LiveCounters::snapshot();
        assert_eq!(after.watch_slots, before.watch_slots);
        assert_eq!(after.watch_pending_reads, before.watch_pending_reads);
        assert_eq!(after.handles(), before.handles());
        assert_eq!(after.threads, before.threads);
    }

    /// §1.2 acceptance: a real UIA client (another thread, as Narrator would be another process)
    /// reads the list, its rows with column values, the column headers, the selection and the
    /// focused row, and can select rows and sort through header items.
    #[test]
    fn uia_client_reads_list_rows_columns_selection_and_focus() {
        use windows::Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        };
        use windows::Win32::UI::Accessibility::*;

        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let dir = TempDir::create("qx-uia", 0);
        std::fs::create_dir(dir.0.join("a_dir")).unwrap();
        std::fs::write(dir.0.join("file2.txt"), [0u8; 20]).unwrap();
        std::fs::write(dir.0.join("file10.txt"), [0u8; 5]).unwrap();
        let path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();

        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::Single,
                paths: vec![path],
                slow_net_ms: 2_000,
                io_hooks: qx_core::io_pool::IoTestHooks::default(),
                ..StartupConfig::default()
            },
            true,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref()
                    .is_some_and(|a| !a.panes[0].loading && a.panes[0].view().len() == 3)
            })
        }));
        let pane_hwnd = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].hwnd().0 as isize);
        set_focus(HWND(pane_hwnd as *mut core::ffi::c_void));

        let client = std::thread::spawn(move || -> windows::core::Result<Vec<String>> {
            // SAFETY: test-only UIA client on its own MTA thread.
            unsafe {
                CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
                let txt = |b: windows::core::BSTR| String::from_utf16_lossy(&b);
                let uia: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
                let list = uia.ElementFromHandle(HWND(pane_hwnd as *mut core::ffi::c_void))?;
                let mut out = vec![
                    format!("list:{}", list.CurrentControlType()?.0),
                    format!("name:{}", txt(list.CurrentName()?)),
                ];
                let all = list.FindAll(TreeScope_Children, &uia.CreateTrueCondition()?)?;
                let mut kinds = Vec::new();
                for i in 0..all.Length()? {
                    let e = all.GetElement(i)?;
                    kinds.push(e.CurrentControlType()?.0);
                    if e.CurrentControlType()? == UIA_ListItemControlTypeId {
                        out.push(format!("item:{}", txt(e.CurrentName()?)));
                    }
                }
                out.push(format!("kinds:{kinds:?}"));
                let grid: IUIAutomationGridPattern = list.GetCurrentPatternAs(UIA_GridPatternId)?;
                out.push(format!(
                    "grid:{}x{}",
                    grid.CurrentRowCount()?,
                    grid.CurrentColumnCount()?
                ));
                out.push(format!(
                    "cell11:{}",
                    txt(grid.GetItem(1, 1)?.CurrentName()?)
                ));
                let table: IUIAutomationTablePattern =
                    list.GetCurrentPatternAs(UIA_TablePatternId)?;
                let heads = table.GetCurrentColumnHeaders()?;
                let mut names = Vec::new();
                for i in 0..heads.Length()? {
                    let h = heads.GetElement(i)?;
                    names.push(format!(
                        "{}={}",
                        txt(h.CurrentName()?),
                        txt(h.CurrentItemStatus()?)
                    ));
                }
                out.push(format!("headers:{}", names.join("|")));
                let cell_header: IUIAutomationTableItemPattern = grid
                    .GetItem(2, 3)?
                    .GetCurrentPatternAs(UIA_TableItemPatternId)?;
                out.push(format!(
                    "cell23header:{}",
                    txt(cell_header
                        .GetCurrentColumnHeaderItems()?
                        .GetElement(0)?
                        .CurrentName()?)
                ));

                // Select row 2 through SelectionItem; the list's selection and focus follow.
                let row2 = grid.GetItem(2, 0)?.GetCachedParent().or_else(|_| {
                    uia.ControlViewWalker()?
                        .GetParentElement(&grid.GetItem(2, 0)?)
                })?;
                let sel: IUIAutomationSelectionItemPattern =
                    row2.GetCurrentPatternAs(UIA_SelectionItemPatternId)?;
                sel.Select()?;
                let selection: IUIAutomationSelectionPattern =
                    list.GetCurrentPatternAs(UIA_SelectionPatternId)?;
                let current = selection.GetCurrentSelection()?;
                out.push(format!(
                    "selected:{}",
                    txt(current.GetElement(0)?.CurrentName()?)
                ));
                out.push(format!(
                    "focused:{}",
                    txt(uia.GetFocusedElement()?.CurrentName()?)
                ));

                // Invoke the "Size" header: rows re-sort by size (file10 = 5 B before file2 = 20 B).
                let size_head: IUIAutomationInvokePattern = heads
                    .GetElement(1)?
                    .GetCurrentPatternAs(UIA_InvokePatternId)?;
                size_head.Invoke()?;
                out.push(format!(
                    "after-sort-row1:{}",
                    txt(grid.GetItem(1, 0)?.CurrentName()?)
                ));
                Ok(out)
            }
        });
        while !client.is_finished() {
            pump_pending_messages();
            std::thread::sleep(Duration::from_millis(2));
        }
        let out = client.join().unwrap().unwrap();
        let find = |k: &str| {
            out.iter()
                .find(|l| l.starts_with(k))
                .cloned()
                .unwrap_or_default()
        };
        assert_eq!(
            find("list:"),
            format!("list:{}", UIA_ListControlTypeId.0),
            "{out:?}"
        );
        assert!(find("name:").contains("Pane 1 files"), "{out:?}");
        let items: Vec<&String> = out.iter().filter(|l| l.starts_with("item:")).collect();
        assert_eq!(items.len(), 3, "{out:?}");
        assert!(items[0].starts_with("item:a_dir, Modified: "), "{out:?}");
        assert!(
            items[1].starts_with("item:file2.txt, Size: 20 B, Modified: "),
            "{out:?}"
        );
        assert!(items[1].contains(", Type: "), "{out:?}");
        assert!(
            items[2].starts_with("item:file10.txt, Size: 5 B"),
            "{out:?}"
        );
        assert!(
            find("kinds:").contains(&UIA_HeaderControlTypeId.0.to_string()),
            "{out:?}"
        );
        assert_eq!(find("grid:"), "grid:3x4");
        assert_eq!(find("cell11:"), "cell11:20 B");
        assert_eq!(
            find("headers:"),
            "headers:Name=Sorted ascending|Size=|Modified=|Type="
        );
        assert_eq!(find("cell23header:"), "cell23header:Type");
        assert!(
            find("selected:").starts_with("selected:file10.txt"),
            "{out:?}"
        );
        assert!(
            find("focused:").starts_with("focused:file10.txt"),
            "{out:?}"
        );
        assert_eq!(find("after-sort-row1:"), "after-sort-row1:file10.txt");
        APP.with_borrow(|s| {
            let p = &s.as_ref().unwrap().panes[0];
            assert_eq!(p.sort_spec().column, SortColumn::Size);
            assert!(p.uia.is_some());
        });
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
    }

    /// Opens a single-pane window on a fresh folder holding the folders `names`.
    fn uia_test_window(tag: &str, names: &[&str]) -> (TempDir, OwnedWindow, isize) {
        let dir = TempDir::create(tag, 0);
        for n in names {
            std::fs::create_dir(dir.0.join(n)).unwrap();
        }
        let path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::Single,
                paths: vec![path],
                slow_net_ms: 2_000,
                io_hooks: qx_core::io_pool::IoTestHooks::default(),
                ..StartupConfig::default()
            },
            true,
        )
        .unwrap();
        let want = names.len();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref()
                    .is_some_and(|a| !a.panes[0].loading && a.panes[0].view().len() == want)
            })
        }));
        let pane_hwnd = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].hwnd().0 as isize);
        (dir, main_win, pane_hwnd)
    }

    fn pane0_path() -> String {
        APP.with_borrow(|s| {
            String::from_utf16_lossy(&s.as_ref().unwrap().panes[0].active_tab().path_display)
        })
    }

    /// Row and cell providers kept from before a re-sort stay bound to THEIR item (A = b_dir):
    /// after B (c_dir) moves into A's old row they never report B's name, leave B selected and
    /// unopened, and the old cell's focus and its parent's Invoke act on A, not B. Once A's load is gone (the pane
    /// navigated), the old providers fail with UIA_E_ELEMENTNOTAVAILABLE. Requests whose
    /// generation or item no longer match activate nothing.
    #[test]
    fn uia_invoke_after_reorder_opens_the_original_item_or_fails() {
        use windows::Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        };
        use windows::Win32::UI::Accessibility::*;

        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let (_dir, main_win, pane_hwnd) = uia_test_window("qx-uia-invoke", &["b_dir", "c_dir"]);

        // Stale requests straight to the source: wrong generation, then an item that is gone.
        let generation = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].generation);
        let b_dir: Vec<u16> = "b_dir".encode_utf16().collect();
        for item in [
            qx_win::uia::UiaItem {
                generation: generation.wrapping_add(1),
                name: b_dir.clone(),
            },
            qx_win::uia::UiaItem {
                generation,
                name: "gone_dir".encode_utf16().collect(),
            },
        ] {
            assert!(qx_win::uia::UiaListSource::invoke(
                &UIA_SOURCE,
                pane_hwnd,
                0,
                item
            ));
            pump_pending_messages();
            assert!(
                !pane0_path().ends_with("_dir"),
                "stale request must activate nothing"
            );
        }

        let client = std::thread::spawn(move || -> windows::core::Result<Vec<String>> {
            // SAFETY: test-only UIA client on its own MTA thread.
            unsafe {
                CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
                let txt = |b: windows::core::BSTR| String::from_utf16_lossy(&b);
                let uia: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
                let list = uia.ElementFromHandle(HWND(pane_hwnd as *mut core::ffi::c_void))?;
                let grid: IUIAutomationGridPattern = list.GetCurrentPatternAs(UIA_GridPatternId)?;
                let selection: IUIAutomationSelectionPattern =
                    list.GetCurrentPatternAs(UIA_SelectionPatternId)?;
                let selected = || -> windows::core::Result<String> {
                    let sel = selection.GetCurrentSelection()?;
                    Ok(if sel.Length()? == 0 {
                        "none".into()
                    } else {
                        txt(sel.GetElement(0)?.CurrentName()?)
                    })
                };
                let walker = uia.ControlViewWalker()?;
                let row_at = |r: i32| walker.GetParentElement(&grid.GetItem(r, 0)?);
                let mut out = Vec::new();

                // Keep A's row and A's name cell (grid row 0: b_dir, c_dir by name ascending).
                let old_row = row_at(0)?;
                let old_cell = grid.GetItem(0, 0)?;
                let a_id = old_row.GetRuntimeId()?;
                // Re-sort: Name header again = descending, so B (c_dir) moves into row 0.
                let table: IUIAutomationTablePattern =
                    list.GetCurrentPatternAs(UIA_TablePatternId)?;
                let name_head: IUIAutomationInvokePattern = table
                    .GetCurrentColumnHeaders()?
                    .GetElement(0)?
                    .GetCurrentPatternAs(UIA_InvokePatternId)?;
                name_head.Invoke()?;
                // Select B through a fresh provider.
                let b_sel: IUIAutomationSelectionItemPattern =
                    row_at(0)?.GetCurrentPatternAs(UIA_SelectionItemPatternId)?;
                b_sel.Select()?;
                out.push(format!("selected:{}", selected()?));
                // A's runtime id moved with A (now row 1); row 0 (B) has a different one.
                let (row1_id, row0_id) = (row_at(1)?.GetRuntimeId()?, row_at(0)?.GetRuntimeId()?);
                let follows = uia.CompareRuntimeIds(a_id, row1_id)?.as_bool()
                    && !uia.CompareRuntimeIds(a_id, row0_id)?.as_bool();
                for sa in [a_id, row1_id, row0_id] {
                    let _ = windows::Win32::System::Ole::SafeArrayDestroy(sa);
                }
                out.push(format!("id_follows_item:{follows}"));

                // A's old providers report A, not B.
                out.push(format!("old_row_name:{}", txt(old_row.CurrentName()?)));
                out.push(format!("old_cell_name:{}", txt(old_cell.CurrentName()?)));
                let old_sel: IUIAutomationSelectionItemPattern =
                    old_row.GetCurrentPatternAs(UIA_SelectionItemPatternId)?;
                out.push(format!(
                    "old_row_selected:{}",
                    old_sel.CurrentIsSelected()?.as_bool()
                ));
                // Reading A's old providers leaves B selected. (RemoveFromSelection is not
                // exercised through the client: UIA core focuses the element first, which here
                // selects A by design.)
                out.push(format!("after_reads:{}", selected()?));
                // The old cell's SetFocus selects A (its own item), never B.
                old_cell.SetFocus()?;
                out.push(format!("after_cell_focus:{}", selected()?));
                // The old cell's parent is A's row; invoking it opens A, not B.
                let parent = walker.GetParentElement(&old_cell)?;
                out.push(format!("cell_parent:{}", txt(parent.CurrentName()?)));
                let inv: IUIAutomationInvokePattern =
                    parent.GetCurrentPatternAs(UIA_InvokePatternId)?;
                inv.Invoke()?;
                // After the pane navigated into A, A's old load is gone.
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let gone = loop {
                    match old_row.CurrentName() {
                        Err(e) => break e.code().0,
                        Ok(_) if std::time::Instant::now() > deadline => break 0,
                        Ok(_) => std::thread::sleep(Duration::from_millis(10)),
                    }
                };
                out.push(format!("gone:{gone:#x}"));
                Ok(out)
            }
        });
        while !client.is_finished() {
            pump_pending_messages();
            std::thread::sleep(Duration::from_millis(2));
        }
        let out = client.join().unwrap().unwrap();
        let find = |k: &str| {
            out.iter()
                .find(|l| l.starts_with(k))
                .cloned()
                .unwrap_or_default()
        };
        assert!(find("selected:").starts_with("selected:c_dir"), "{out:?}");
        assert!(
            find("old_row_name:").starts_with("old_row_name:b_dir"),
            "{out:?}"
        );
        assert_eq!(find("old_cell_name:"), "old_cell_name:b_dir", "{out:?}");
        assert_eq!(find("id_follows_item:"), "id_follows_item:true", "{out:?}");
        assert_eq!(
            find("old_row_selected:"),
            "old_row_selected:false",
            "{out:?}"
        );
        assert!(
            find("after_reads:").starts_with("after_reads:c_dir"),
            "{out:?}"
        );
        assert!(
            find("after_cell_focus:").starts_with("after_cell_focus:b_dir"),
            "{out:?}"
        );
        assert!(
            find("cell_parent:").starts_with("cell_parent:b_dir"),
            "{out:?}"
        );
        assert_eq!(
            find("gone:"),
            format!("gone:{:#x}", UIA_E_ELEMENTNOTAVAILABLE as i32),
            "{out:?}"
        );
        assert!(
            wait_until(Duration::from_secs(5), || pane0_path().ends_with("b_dir")),
            "the old cell's parent must open b_dir, got {}",
            pane0_path()
        );
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
    }

    /// Two Invokes before the first is dispatched: the second is rejected (not merged or
    /// swapped in), and only the first item opens.
    #[test]
    fn second_uia_invoke_before_dispatch_is_rejected() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let (_dir, main_win, pane_hwnd) = uia_test_window("qx-uia-twice", &["x_dir", "y_dir"]);
        let generation = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].generation);
        let item = |n: &str| qx_win::uia::UiaItem {
            generation,
            name: n.encode_utf16().collect(),
        };
        let src = &UIA_SOURCE;
        assert!(qx_win::uia::UiaListSource::invoke(
            src,
            pane_hwnd,
            0,
            item("x_dir")
        ));
        assert!(!qx_win::uia::UiaListSource::invoke(
            src,
            pane_hwnd,
            1,
            item("y_dir")
        ));
        pump_pending_messages();
        assert!(
            wait_until(Duration::from_secs(5), || pane0_path().ends_with("x_dir")),
            "the first request must open x_dir, got {}",
            pane0_path()
        );
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
    }

    /// A folder opened through a link is classified by where the opened handle really points:
    /// the local-volume check sees the junction's TARGET (here faked as remote by the hook), and
    /// then .exe/.ico rows take the type-icon path. A plain local folder keeps per-file icons; a
    /// local trailing-dot folder (`reports.`, next to `reports`) takes the type-icon path too.
    /// `ImageList_Draw` on the shell's image list can pump COM messages, dispatching nested
    /// `WM_PAINT`s (QA: a populated folder after a tab add or address change aborted on a double
    /// borrow). Icons must be drawn with `APP` released; the hook stands in for that pump.
    #[test]
    fn icon_draws_in_populated_folder_run_with_app_released_and_survive_nested_paints() {
        thread_local! {
            static DRAWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
            static NESTED_PAINTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
            static ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        fn pump_like_com() {
            assert!(
                !app_is_borrowed(),
                "a system-image-list icon was drawn while APP was borrowed"
            );
            DRAWS.set(DRAWS.get() + 1);
            if ARMED.replace(false) {
                let panes = APP.with_borrow(|s| {
                    s.as_ref()
                        .unwrap()
                        .panes
                        .iter()
                        .map(Pane::hwnd)
                        .collect::<Vec<_>>()
                });
                for h in panes {
                    invalidate_rect(h, None);
                }
                let before = DRAWS.get();
                pump_pending_messages();
                NESTED_PAINTS.set(NESTED_PAINTS.get() + DRAWS.get() - before);
            }
        }

        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::create("qx-icon-paint", 12);
        for i in 0..4 {
            std::fs::create_dir(dir.0.join(format!("sub{i}"))).unwrap();
        }
        for ext in ["zip", "docx", "png", "html"] {
            std::fs::write(dir.0.join(format!("doc.{ext}")), b"x").unwrap();
        }
        let path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();
        let before = qx_win::LiveCounters::snapshot();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::TwoSideBySide,
                paths: vec![path.clone(), path.clone()],
                ..StartupConfig::default()
            },
            true,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref()
                    .is_some_and(|a| a.panes.iter().all(|p| !p.loading))
            })
        }));
        crate::list_pane::BEFORE_ICON_DRAW.set(Some(pump_like_com));
        ARMED.set(true);
        // Wait for shell icons, then repaint after adding a tab and re-entering the address.
        assert!(
            wait_until(Duration::from_secs(10), || {
                // Icons may already be cached (warm shell): keep asking for a repaint.
                for h in APP.with_borrow(|s| {
                    s.as_ref()
                        .unwrap()
                        .panes
                        .iter()
                        .map(Pane::hwnd)
                        .collect::<Vec<_>>()
                }) {
                    invalidate_rect(h, None);
                }
                DRAWS.get() > 0
            }),
            "no system-image-list icon was drawn"
        );
        open_tab_in_pane(0, None);
        let edit = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].edit_hwnd());
        let pane_id = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].id);
        submit_address_bar_for_pane_id(pane_id, &get_window_text_utf16(edit));
        ARMED.set(true);
        assert!(wait_until(Duration::from_secs(5), || {
            !ARMED.get()
                && APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| a.panes.iter().all(|p| !p.loading))
                })
        }));
        crate::list_pane::BEFORE_ICON_DRAW.set(None);
        assert!(
            NESTED_PAINTS.get() > 0,
            "the simulated pump never re-entered a paint"
        );
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn folder_behind_link_to_non_local_target_uses_type_icons() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = TempDir::create("qx-link-icons", 0);
        let (target, link, local) = (
            root.0.join("target"),
            root.0.join("link"),
            root.0.join("local"),
        );
        for d in [&target, &local] {
            std::fs::create_dir(d).unwrap();
            for f in ["a.exe", "b.ico"] {
                std::fs::write(d.join(f), b"x").unwrap();
            }
        }
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        // `reports.` only exists verbatim; without `\\?\` the shell would read its sibling.
        let dotted = PathBuf::from(format!(r"\\?\{}", root.0.join("reports.").display()));
        for d in [&dotted, &root.0.join("reports")] {
            std::fs::create_dir(d).unwrap();
            for f in ["a.exe", "b.ico"] {
                std::fs::write(d.join(f), b"x").unwrap();
            }
        }

        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_hook = seen.clone();
        let hooks = qx_core::io_pool::IoTestHooks {
            local_hook: Some(Arc::new(move |final_path: &[u16]| {
                let p = String::from_utf16_lossy(final_path);
                let remote = p.ends_with(r"\target");
                seen_hook.lock().unwrap().push(p);
                if remote {
                    Some(false)
                } else {
                    qx_core::path::final_path_is_local(final_path)
                }
            })),
            ..Default::default()
        };
        let wide = |p: &PathBuf| WidePath::from_os_str(p.as_os_str()).unwrap();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::Three,
                paths: vec![wide(&link), wide(&local), wide(&dotted)],
                slow_net_ms: 2_000,
                io_hooks: hooks,
                ..StartupConfig::default()
            },
            true,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref().is_some_and(|a| {
                    a.panes[..3]
                        .iter()
                        .all(|p| !p.loading && p.view().len() == 2)
                })
            })
        }));
        let seen = seen.lock().unwrap().clone();
        assert!(seen.iter().any(|p| p.ends_with(r"\target")), "{seen:?}");
        assert!(!seen.iter().any(|p| p.ends_with(r"\link")), "{seen:?}");

        APP.with_borrow(|s| {
            let app = s.as_ref().unwrap();
            let mut buf = Vec::new();
            // (pane, verified local, per-file icon): the trailing-dot folder is local, but its
            // lookup path cannot drop `\\?\` without naming `reports`, so it uses the type icon.
            for (i, want_local, want_file) in [(0, false, false), (1, true, true), (2, true, false)]
            {
                let tab = app.panes[i].active_tab();
                assert_eq!(tab.listing.local_dir.is_some(), want_local, "pane {i}");
                for f in ["a.exe", "b.ico"] {
                    let name: Vec<u16> = f.encode_utf16().collect();
                    let path = crate::list_pane::per_file_icon_path(tab, &name, 0x20, &mut buf);
                    assert_eq!(path.is_some(), want_file, "pane {i} {f}");
                }
            }
        });
        shutdown_main_window(main_win);
    }

    /// Per-file icon paths come from the final path verified when the folder was opened, not
    /// from the address-bar path: after the link is retargeted (here to a folder holding the same
    /// file names), the lookup still names the first target and never the new one.
    #[test]
    fn retargeted_link_does_not_send_the_new_target_to_the_shell() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = TempDir::create("qx-link-retarget", 0);
        let (first, second, link) = (
            root.0.join("first"),
            root.0.join("second"),
            root.0.join("link"),
        );
        for d in [&first, &second] {
            std::fs::create_dir(d).unwrap();
            std::fs::write(d.join("a.exe"), b"x").unwrap();
        }
        let junction = |target: &PathBuf| {
            let out = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(target)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        junction(&first);
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::Single,
                paths: vec![WidePath::from_os_str(link.as_os_str()).unwrap()],
                slow_net_ms: 2_000,
                io_hooks: qx_core::io_pool::IoTestHooks::default(),
                ..StartupConfig::default()
            },
            true,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref()
                    .is_some_and(|a| !a.panes[0].loading && a.panes[0].view().len() == 1)
            })
        }));

        // Retarget while the listing stays as enumerated (no messages pumped in between).
        std::fs::remove_dir(&link).unwrap();
        junction(&second);
        // `canonicalize` resolves the same way (`\\?\X:\...`, long names); compare plain forms.
        let plain = |p: &PathBuf| {
            let c = std::fs::canonicalize(p).unwrap();
            c.to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_lowercase()
        };
        let (first_dir, second_dir) = (plain(&first), plain(&second));
        assert_eq!(
            plain(&link),
            second_dir,
            "the link now points at the second folder"
        );

        let looked_up = APP.with_borrow(|s| {
            let tab = s.as_ref().unwrap().panes[0].active_tab();
            let name: Vec<u16> = "a.exe".encode_utf16().collect();
            let mut buf = Vec::new();
            crate::list_pane::per_file_icon_path(tab, &name, 0x20, &mut buf)
                .map(|p| String::from_utf16_lossy(p).to_lowercase())
        });
        assert_eq!(looked_up, Some(format!(r"{first_dir}\a.exe")));
        shutdown_main_window(main_win);
    }

    fn pane_has_name(pane_idx: usize, expected: &str) -> bool {
        let want: Vec<u16> = expected.encode_utf16().collect();
        APP.with_borrow(|s| {
            let pane = s.as_ref()?.panes.get(pane_idx)?;
            let found = pane.listing().find_index_by_name(&want).is_some();
            Some(found)
        })
        .unwrap_or(false)
    }

    /// End-to-end GUI test: New Folder, Inline Rename, Copy to Other Pane, Internal Drag-Between-
    /// Panes (Move), Cut/Paste, and Permanent Delete all run off the UI thread and update both
    /// panes automatically through the `Watcher` without manual refreshes.
    #[test]
    fn file_ops_between_panes_update_through_watcher_including_drag_rename_and_delete() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = TempDir::create("qx-ui-fileops", 0);
        let dir_a = root.0.join("pane_a");
        let dir_b = root.0.join("pane_b");
        std::fs::create_dir(&dir_a).unwrap();
        std::fs::create_dir(&dir_b).unwrap();
        std::fs::write(dir_a.join("alpha.txt"), b"hello-alpha").unwrap();
        std::fs::write(dir_a.join("beta.txt"), b"hello-beta").unwrap();

        let wp_a = WidePath::from_os_str(dir_a.as_os_str()).unwrap();
        let wp_b = WidePath::from_os_str(dir_b.as_os_str()).unwrap();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::TwoSideBySide,
                paths: vec![wp_a.clone(), wp_b.clone()],
                slow_net_ms: 2_000,
                io_hooks: qx_core::io_pool::IoTestHooks::default(),
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref().is_some_and(|a| {
                    !a.panes[0].loading
                        && !a.panes[1].loading
                        && a.panes[0].watch.is_some()
                        && a.panes[1].watch.is_some()
                        && a.panes[0].view().len() == 2
                        && a.panes[1].view().is_empty()
                })
            })
        }));

        // 1. New Folder via `FileOpQueue` -> Pane 0 updates through watcher!
        submit_file_op(FileOpRequest::NewFolder {
            parent: wp_a.clone(),
            folder_name: "created_dir".encode_utf16().collect(),
        });
        assert!(
            wait_until(Duration::from_secs(5), || pane_has_name(0, "created_dir")),
            "watcher must surface newly created folder in pane 0"
        );

        // 2. Inline Rename on `alpha.txt` -> `alpha_renamed.txt` -> Pane 0 updates through watcher!
        let pane0_id = APP.with_borrow_mut(|s| {
            let app = s.as_mut().unwrap();
            let pane = &mut app.panes[0];
            let want: Vec<u16> = "alpha.txt".encode_utf16().collect();
            let entry_idx = pane.listing().find_index_by_name(&want).unwrap();
            let row = pane.view().row_of_entry(entry_idx).unwrap();
            let _ = pane.select_row(Some(row), &app.theme);
            pane.id
        });
        start_inline_rename(0);
        let edit_hwnd = APP.with_borrow(|s| {
            s.as_ref().unwrap().panes[0]
                .rename_edit
                .as_ref()
                .map(|r| r.edit.hwnd())
        });
        assert!(edit_hwnd.is_some(), "inline rename EDIT must be created");
        if let Some(eh) = edit_hwnd {
            let new_name_w = WideCString::new("alpha_renamed.txt").unwrap();
            // SAFETY: Valid owned child EDIT handle and NUL-terminated UTF-16 string.
            let _ = unsafe {
                windows::Win32::UI::WindowsAndMessaging::SetWindowTextW(
                    eh,
                    windows::core::PCWSTR(new_name_w.as_slice_with_nul().as_ptr()),
                )
            };
        }
        finish_inline_rename_for_pane_id(pane0_id, true, false);
        assert!(
            wait_until(Duration::from_secs(5), || {
                !pane_has_name(0, "alpha.txt") && pane_has_name(0, "alpha_renamed.txt")
            }),
            "watcher must reflect inline rename in pane 0"
        );

        // 3. Copy `alpha_renamed.txt` to Pane 1 via `CMD_FILE_COPY_OTHER_PANE` -> Pane 1 updates!
        APP.with_borrow_mut(|s| {
            let app = s.as_mut().unwrap();
            app.active_pane = 0;
            let want: Vec<u16> = "alpha_renamed.txt".encode_utf16().collect();
            let idx = app.panes[0].listing().find_index_by_name(&want).unwrap();
            let row = app.panes[0].view().row_of_entry(idx).unwrap();
            let _ = app.panes[0].select_row(Some(row), &app.theme);
        });
        dispatch_command(CMD_FILE_COPY_OTHER_PANE);
        assert!(
            wait_until(Duration::from_secs(5), || {
                pane_has_name(1, "alpha_renamed.txt")
            }),
            "watcher must show copied file in pane 1"
        );
        assert!(pane_has_name(0, "alpha_renamed.txt"));
        assert_eq!(
            std::fs::read(dir_b.join("alpha_renamed.txt")).unwrap(),
            b"hello-alpha"
        );

        // 4. Internal Drag Between Panes: drag `beta.txt` from Pane 0 onto Pane 1 (same volume -> Move)!
        let pane1_center_screen = APP.with_borrow_mut(|s| {
            let app = s.as_mut().unwrap();
            let p1 = app.panes[1].hwnd();
            let rc = get_client_rect(p1);
            let center = POINT {
                x: (rc.left + rc.right) / 2,
                y: app.theme.header_height + 24,
            };
            let screen = client_to_screen(p1, center);
            app.drag = Some(InternalDrag {
                gesture_id: 0,
                src_pane_idx: 0,
                src_pane_id: app.panes[0].id,
                src_path: wp_a.clone(),
                src_local_dir: app.panes[0].listing().local_dir.clone(),
                items: vec!["beta.txt".encode_utf16().collect()],
                capture_id: None,
                expected_identities: None,
                clicked_row: 0,
                preserve_multi_until_up: false,
                start_screen: POINT { x: 0, y: 0 },
                active: false,
                target_pane_idx: None,
                target_folder_row: None,
                target_dir: None,
                is_copy: false,
            });
            screen
        });
        update_internal_drag(pane1_center_screen);
        APP.with_borrow(|s| {
            let app = s.as_ref().unwrap();
            assert_eq!(
                app.panes[1].drop_highlight,
                Some(None),
                "target pane must highlight during internal drag"
            );
        });
        finish_internal_drag();
        APP.with_borrow(|s| {
            let app = s.as_ref().unwrap();
            assert_eq!(
                app.panes[1].drop_highlight, None,
                "drop highlight must clear"
            );
        });
        assert!(
            wait_until(Duration::from_secs(5), || {
                !pane_has_name(0, "beta.txt") && pane_has_name(1, "beta.txt")
            }),
            "internal drag move must update both panes via watcher"
        );

        // 5. Cut from Pane 1 + Paste into Pane 0 -> moves `beta.txt` back via watcher!
        APP.with_borrow_mut(|s| {
            let app = s.as_mut().unwrap();
            let want: Vec<u16> = "beta.txt".encode_utf16().collect();
            let idx = app.panes[1].listing().find_index_by_name(&want).unwrap();
            let row = app.panes[1].view().row_of_entry(idx).unwrap();
            let _ = app.panes[1].select_row(Some(row), &app.theme);
        });
        copy_or_cut_selected(1, true);
        paste_into_pane(0);
        assert!(
            wait_until(Duration::from_secs(5), || {
                pane_has_name(0, "beta.txt") && !pane_has_name(1, "beta.txt")
            }),
            "cut/paste must move file back and update both panes via watcher"
        );

        // 6. Permanent Delete of `beta.txt` -> disappears from Pane 0 via watcher!
        submit_file_op(FileOpRequest::PermanentDelete {
            items: vec![(wp_a.clone(), "beta.txt".encode_utf16().collect())],
        });
        assert!(
            wait_until(Duration::from_secs(5), || !pane_has_name(0, "beta.txt")),
            "permanent delete must remove item from pane 0 via watcher"
        );

        shutdown_main_window(main_win);
    }

    fn select_only(pane_idx: usize, name: &str) {
        APP.with_borrow_mut(|s| {
            let app = s.as_mut().unwrap();
            let want: Vec<u16> = name.encode_utf16().collect();
            let idx = app.panes[pane_idx]
                .listing()
                .find_index_by_name(&want)
                .unwrap();
            let row = app.panes[pane_idx].view().row_of_entry(idx).unwrap();
            let _ = app.panes[pane_idx].select_row(Some(row), &app.theme);
        });
    }

    /// Operations enter the `FileOpQueue` in the order the user issued them: a fast identity
    /// capture issued second never lets its operation overtake one whose capture is still slow.
    #[test]
    fn slow_capture_followed_by_fast_one_runs_in_issue_order() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = TempDir::create("qx-ui-issue-order", 0);
        let dir_a = root.0.join("pane_a");
        let dir_b = root.0.join("pane_b");
        std::fs::create_dir(&dir_a).unwrap();
        std::fs::create_dir(&dir_b).unwrap();
        std::fs::write(dir_a.join("alpha.txt"), b"alpha").unwrap();
        std::fs::write(dir_a.join("beta.txt"), b"beta").unwrap();
        let wp_a = WidePath::from_os_str(dir_a.as_os_str()).unwrap();
        let wp_b = WidePath::from_os_str(dir_b.as_os_str()).unwrap();

        // Capture #1 (issued first) is held until released; capture #2 finishes at once.
        let release = Arc::new(AtomicBool::new(false));
        let gate = Arc::clone(&release);
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::TwoSideBySide,
                paths: vec![wp_a, wp_b],
                slow_net_ms: 2_000,
                io_hooks: qx_core::io_pool::IoTestHooks {
                    capture_hook: Some(Arc::new(move |id, _| {
                        while id == 1 && !gate.load(Ordering::Acquire) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    })),
                    ..Default::default()
                },
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref()
                    .is_some_and(|a| !a.panes[0].loading && a.panes[0].view().len() == 2)
            })
        }));

        select_only(0, "alpha.txt");
        transfer_to_other_pane(0, false); // copy alpha -> B (slow capture)
        select_only(0, "beta.txt");
        transfer_to_other_pane(0, true); // move beta -> B (fast capture)

        assert!(
            wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        a.pending_captures.len() == 1 && a.pending_captures[0].request_id == 1
                    })
                })
            }),
            "the fast capture must finish while the slow one is held"
        );
        let _ = wait_until(Duration::from_millis(300), || false);
        let waiting = APP.with_borrow(|s| s.as_ref().map(|a| a.issued.ops.len()));
        assert_eq!(
            waiting,
            Some(2),
            "nothing may enter the FIFO ahead of the slow op"
        );
        assert!(
            dir_a.join("beta.txt").exists() && !dir_b.join("beta.txt").exists(),
            "the later move must not overtake the earlier copy"
        );

        release.store(true, Ordering::Release);
        assert!(
            wait_until(Duration::from_secs(10), || {
                dir_b.join("alpha.txt").exists()
                    && dir_b.join("beta.txt").exists()
                    && !dir_a.join("beta.txt").exists()
            }),
            "both operations must run once the slow capture is ready"
        );
        assert!(APP.with_borrow(|s| s.as_ref().is_some_and(|a| a.issued.ops.is_empty())));

        shutdown_main_window(main_win);
    }

    /// Verifies multi-selection (Ctrl+Click toggle, Shift+Range, Ctrl+A), naming helpers, and
    /// progress strip layout/hit-testing/report banner formatting.
    #[test]
    fn multi_selection_and_progress_strip_helpers_work_cleanly() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let dir = TempDir::create("qx-ui-multisel", 5);
        let wp = WidePath::from_os_str(dir.0.as_os_str()).unwrap();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::Single,
                paths: vec![wp],
                slow_net_ms: 2_000,
                io_hooks: qx_core::io_pool::IoTestHooks::default(),
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref()
                    .is_some_and(|a| !a.panes[0].loading && a.panes[0].view().len() == 5)
            })
        }));

        APP.with_borrow_mut(|s| {
            let app = s.as_mut().unwrap();
            let pane = &mut app.panes[0];
            let _ = pane.select_row(Some(1), &app.theme);
            assert_eq!(pane.selected_entry_names().len(), 1);
            let _ = pane.toggle_row_selection(3, &app.theme);
            assert_eq!(pane.selected_entry_names().len(), 2);
            assert!(pane.active_tab().is_row_selected(1));
            assert!(pane.active_tab().is_row_selected(3));
            let _ = pane.extend_selection_to(4, &app.theme);
            assert_eq!(pane.selected_entry_names().len(), 2); // 3..=4
            pane.select_all();
            assert_eq!(pane.selected_entry_names().len(), 5);
        });

        // Unique folder naming & rename stem selection.
        let existing = vec![
            "New folder".encode_utf16().collect(),
            "NEW FOLDER (2)".encode_utf16().collect(),
        ];
        assert_eq!(
            String::from_utf16_lossy(&unique_new_folder_name(&existing)),
            "New folder (3)"
        );
        assert_eq!(
            rename_stem_selection_end(
                &"report.final.txt".encode_utf16().collect::<Vec<_>>(),
                false
            ),
            12
        );
        assert_eq!(
            rename_stem_selection_end(&"my.folder".encode_utf16().collect::<Vec<_>>(), true),
            -1
        );

        // Progress strip height is 0 when hidden, positive when active, and hit-tests Cancel/Dismiss.
        APP.with_borrow(|s| {
            let app = s.as_ref().unwrap();
            assert_eq!(FileOpBanner::Hidden.height(&app.theme), 0);
            let active = FileOpBanner::Active {
                kind: qx_core::file_ops::OpKind::Copy,
                current_item: "big.bin".encode_utf16().collect(),
                items_done: 1,
                items_total: 4,
                bytes_done: 1024,
                bytes_total: 4096,
                queued_ops: 1,
                cancelling: false,
            };
            let h = active.height(&app.theme);
            assert!(h > 0);
            assert_eq!(
                hit_test_banner(&active, 800, 600, &app.theme, 760, 600 - h / 2),
                BannerHit::Cancel
            );
            let summary = FileOpBanner::Summary {
                text: "Partial move".encode_utf16().collect(),
                is_warning: true,
                unmoved_created_copies: vec![qx_core::file_ops::CreatedDestRecord {
                    parent: WidePath::from_os_str(dir.0.as_os_str()).unwrap(),
                    parent_identity: (1, [1u8; 16]),
                    leaf_name: "x.txt".encode_utf16().collect(),
                    item_identity: (1, [2u8; 16]),
                    is_dir: false,
                    expected_size: 0,
                    expected_main_sha256: Some([0u8; 32]),
                    expected_change_time: 0,
                    expected_last_write_time: 0,
                    expected_streams: qx_core::file_ops::ExpectedStreams::Verified(Vec::new()),
                    expected_was_readonly: false,
                }],
            };
            assert_eq!(
                hit_test_banner(&summary, 800, 600, &app.theme, 760, 600 - h / 2),
                BannerHit::Dismiss
            );
            assert_eq!(
                hit_test_banner(&summary, 800, 600, &app.theme, 660, 600 - h / 2),
                BannerHit::RemoveCopies
            );
        });

        shutdown_main_window(main_win);
    }

    /// Repeated UI file operations and inline-rename open/close cycles must leave RAII debug
    /// counters (`LiveCounters`) strictly at baseline and OS GDI/USER/handle counts flat.
    #[test]
    fn repeated_ui_file_ops_and_inline_rename_return_counters_to_baseline() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let before = qx_win::LiveCounters::snapshot();
        let root = TempDir::create("qx-ui-churn", 0);
        let dir_a = root.0.join("a");
        let dir_b = root.0.join("b");
        std::fs::create_dir(&dir_a).unwrap();
        std::fs::create_dir(&dir_b).unwrap();
        std::fs::write(dir_a.join("seed.txt"), b"seed").unwrap();

        let wp_a = WidePath::from_os_str(dir_a.as_os_str()).unwrap();
        let wp_b = WidePath::from_os_str(dir_b.as_os_str()).unwrap();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::TwoSideBySide,
                paths: vec![wp_a.clone(), wp_b.clone()],
                slow_net_ms: 2_000,
                io_hooks: qx_core::io_pool::IoTestHooks::default(),
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref()
                    .is_some_and(|a| !a.panes[0].loading && !a.panes[1].loading)
            })
        }));

        let mut os_baseline = None;

        for i in 0..14 {
            let folder = format!("f_{i}");
            let renamed = format!("f_{i}_r");
            submit_file_op(FileOpRequest::NewFolder {
                parent: wp_a.clone(),
                folder_name: folder.encode_utf16().collect(),
            });
            assert!(wait_until(Duration::from_secs(5), || pane_has_name(
                0, &folder
            )));

            // Open and cancel inline rename to verify EDIT HWND create/destroy never leaks.
            APP.with_borrow_mut(|s| {
                let app = s.as_mut().unwrap();
                let _ = app.panes[0].select_row(Some(0), &app.theme);
            });
            start_inline_rename(0);
            close_all_inline_renames();

            submit_file_op(FileOpRequest::Rename {
                parent: wp_a.clone(),
                old_name: folder.encode_utf16().collect(),
                new_name: renamed.encode_utf16().collect(),
            });
            assert!(wait_until(Duration::from_secs(5), || pane_has_name(
                0, &renamed
            )));

            submit_file_op(FileOpRequest::Copy {
                items: vec![(wp_a.clone(), renamed.encode_utf16().collect())],
                dst_dir: wp_b.clone(),
            });
            assert!(wait_until(Duration::from_secs(5), || pane_has_name(
                1, &renamed
            )));

            submit_file_op(FileOpRequest::PermanentDelete {
                items: vec![
                    (wp_a.clone(), renamed.encode_utf16().collect()),
                    (wp_b.clone(), renamed.encode_utf16().collect()),
                ],
            });
            assert!(wait_until(Duration::from_secs(5), || {
                !pane_has_name(0, &renamed) && !pane_has_name(1, &renamed)
            }));

            // Snapshot OS counts after 2 warmup cycles (one-time Win32 EDIT/IME/shell init).
            if i == 1 {
                let (gdi, user) = qx_win::metrics::current_process_gui_counts();
                let handles = qx_win::metrics::current_process_handle_count().unwrap();
                os_baseline = Some((gdi, user, handles));
            }
        }

        let (os_gdi_before, os_user_before, os_handles_before) = os_baseline.unwrap();
        let (os_gdi_after, os_user_after) = qx_win::metrics::current_process_gui_counts();
        let os_handles_after = qx_win::metrics::current_process_handle_count().unwrap();
        assert!(
            os_gdi_after <= os_gdi_before + 2,
            "GDI objects grew: {os_gdi_before} -> {os_gdi_after}"
        );
        assert!(
            os_user_after <= os_user_before + 2,
            "USER objects grew: {os_user_before} -> {os_user_after}"
        );
        assert!(
            os_handles_after <= os_handles_before + 4,
            "OS handles grew: {os_handles_before} -> {os_handles_after}"
        );

        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(
            qx_win::LiveCounters::snapshot(),
            before,
            "debug RAII counters leaked after repeated UI file operations"
        );
    }

    /// Closing the main app window while a `FileOpQueue` operation is stalled in
    /// blocking work must return within the bounded shutdown timeout instead of hanging the UI.
    #[test]
    fn closing_app_during_stalled_file_op_returns_within_bound() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let before = qx_win::LiveCounters::snapshot();
        let root = TempDir::create("qx-ui-stall-close", 0);
        let src = root.0.join("src");
        let dst = root.0.join("dst");
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&dst).unwrap();
        std::fs::write(src.join("hang.txt"), b"hang").unwrap();

        let wp_src = WidePath::from_os_str(src.as_os_str()).unwrap();
        let wp_dst = WidePath::from_os_str(dst.as_os_str()).unwrap();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::Single,
                paths: vec![wp_src.clone()],
                slow_net_ms: 2_000,
                io_hooks: qx_core::io_pool::IoTestHooks::default(),
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
        }));

        let gate = Arc::new((
            std::sync::Mutex::new((false, false)),
            std::sync::Condvar::new(),
        ));
        let gate_hook = Arc::clone(&gate);
        APP.with_borrow_mut(|slot| {
            let app = slot.as_mut().unwrap();
            let opts = FileOpOptions {
                hooks: qx_core::file_ops::FileOpTestHooks {
                    before_child_open: Some(Arc::new(move |_| {
                        let (lock, cvar) = &*gate_hook;
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        st.0 = true;
                        cvar.notify_all();
                        let _g = cvar
                            .wait_while(st, |s| !s.1)
                            .unwrap_or_else(|e| e.into_inner());
                    })),
                    ..Default::default()
                },
                ..Default::default()
            };
            let _ = app.file_ops.submit(
                FileOpRequest::Copy {
                    items: vec![(wp_src.clone(), "hang.txt".encode_utf16().collect())],
                    dst_dir: wp_dst.clone(),
                },
                opts,
            );
        });

        {
            let (lock, cvar) = &*gate;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let (st, _) = cvar
                .wait_timeout_while(guard, Duration::from_secs(5), |s| !s.0)
                .unwrap_or_else(|e| e.into_inner());
            assert!(st.0, "file-op worker never reached stalled hook");
        }

        let t0 = Instant::now();
        shutdown_main_window(main_win);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "app close hung while file operation was stalled ({elapsed:?})"
        );

        // Unblock detached worker so live counters return cleanly to baseline.
        {
            let (lock, cvar) = &*gate;
            lock.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
            cvar.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while qx_win::LiveCounters::snapshot() != before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        qx_win::uia::disconnect_all();
        assert_eq!(
            qx_win::LiveCounters::snapshot(),
            before,
            "counters must return to baseline after detached worker finishes"
        );
    }

    #[test]
    fn session_restore_preserves_panes_tabs_paths_sort_and_columns() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-sess-cfg", 0);
        let dir_a = TempDir::create("qx-sess-a", 3);
        let dir_b = TempDir::create("qx-sess-b", 4);
        let dir_c = TempDir::create("qx-sess-c", 2);
        let path_a = WidePath::from_os_str(dir_a.0.as_os_str()).unwrap();
        let path_b = WidePath::from_os_str(dir_b.0.as_os_str()).unwrap();
        let path_c = WidePath::from_os_str(dir_c.0.as_os_str()).unwrap();
        let paths = ConfigPaths::in_dir(&cfg_dir.0);

        let before = qx_win::LiveCounters::snapshot();

        // Session 1: configure layout, tabs, sort, and column widths, then close cleanly.
        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::TwoSideBySide,
                    paths: vec![path_a.clone(), path_c.clone()],
                    cli_override: true,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.config_pending && a.panes.iter().all(|p| !p.loading))
                })
            }));

            open_tab_in_pane(0, Some(path_b.clone()));
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.panes[0].loading && a.panes[0].tabs.len() == 2)
                })
            }));

            sort_pane(0, SortColumn::Size);
            sort_pane(0, SortColumn::Size); // descending
            sort_pane(1, SortColumn::Modified);
            APP.with_borrow_mut(|s| {
                let app = s.as_mut().unwrap();
                app.layout.split_x = 0.38;
                app.panes[0].column_widths = ColumnWidths {
                    size: 140,
                    modified: 175,
                    kind: 155,
                };
            });

            shutdown_main_window(main_win);
        }

        assert!(paths.session_path.is_file(), "session.toml must be written");

        // Session 2: restore from session.toml without CLI path overrides.
        {
            let main_win = create_main_window(
                StartupConfig {
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        !a.config_pending
                            && a.layout.mode == LayoutMode::TwoSideBySide
                            && a.panes.iter().all(|p| !p.loading)
                    })
                })
            }));

            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert_eq!(app.layout.mode, LayoutMode::TwoSideBySide);
                assert!((app.layout.split_x - 0.38).abs() < 0.01);
                assert_eq!(app.panes.len(), 2);
                assert_eq!(app.panes[0].tabs.len(), 2);
                assert_eq!(app.panes[0].tabs.active_index(), 1);
                assert_eq!(app.panes[0].tabs.tabs()[0].path, path_a);
                assert_eq!(app.panes[0].tabs.tabs()[1].path, path_b);
                assert_eq!(
                    app.panes[0].sort_spec(),
                    qx_core::SortSpec {
                        column: SortColumn::Size,
                        descending: true,
                    }
                );
                assert_eq!(
                    app.panes[0].column_widths,
                    ColumnWidths {
                        size: 140,
                        modified: 175,
                        kind: 155,
                    }
                );
                assert_eq!(app.panes[1].path(), &path_c);
                assert_eq!(app.panes[1].sort_spec().column, SortColumn::Modified);
            });

            shutdown_main_window(main_win);
        }

        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn session_restore_with_missing_and_unreachable_paths_never_blocks() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-unreach-cfg", 0);
        let paths = ConfigPaths::in_dir(&cfg_dir.0);

        let missing_local =
            WidePath::from_os_str(cfg_dir.0.join("does-not-exist-subdir").as_os_str()).unwrap();
        let unreachable_unc =
            WidePath::from_str_path(r"\\qx-unreachable.invalid\share\sub").unwrap();
        let hidden_unc = WidePath::from_str_path(r"\\qx-unreachable2.invalid\share").unwrap();

        let session = SessionState {
            layout: LayoutMode::TwoSideBySide,
            split_x: 0.5,
            split_y: 0.5,
            active_pane: 0,
            window: None,
            panes: vec![
                SessionPane {
                    tabs: vec![
                        SessionTab {
                            path: missing_local.clone(),
                            sort: qx_core::SortSpec::default(),
                        },
                        SessionTab {
                            path: hidden_unc.clone(),
                            sort: qx_core::SortSpec::default(),
                        },
                    ],
                    active_tab: 0,
                    columns: ColumnWidths::default(),
                },
                SessionPane {
                    tabs: vec![SessionTab {
                        path: unreachable_unc.clone(),
                        sort: qx_core::SortSpec::default(),
                    }],
                    active_tab: 0,
                    columns: ColumnWidths::default(),
                },
            ],
        };
        session.save(&paths.session_path).unwrap();

        let network_touched = Arc::new(AtomicBool::new(false));
        let net_flag = Arc::clone(&network_touched);
        let open_hook: qx_core::io_pool::OpenHook = Arc::new(move |path, _cancel| {
            if path.is_network() {
                net_flag.store(true, Ordering::Release);
            }
            None
        });

        let before = qx_win::LiveCounters::snapshot();
        let t0 = Instant::now();
        let main_win = create_main_window(
            StartupConfig {
                cli_override: false,
                config_paths: Some(paths),
                io_hooks: qx_core::io_pool::IoTestHooks {
                    open_hook: Some(open_hook),
                    ..Default::default()
                },
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();
        let startup_elapsed = t0.elapsed();
        assert!(
            startup_elapsed < Duration::from_secs(2),
            "restoring missing + unreachable session blocked startup: {startup_elapsed:?}"
        );

        // Wait for off-thread config load + pane 0's missing local path to report unavailable.
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref().is_some_and(|a| {
                    !a.config_pending
                        && a.layout.mode == LayoutMode::TwoSideBySide
                        && a.panes.len() >= 2
                        && !a.panes[0].loading
                        && a.panes[0].active_tab().error_text.is_some()
                })
            })
        }));

        APP.with_borrow(|s| {
            let app = s.as_ref().unwrap();
            // Pane 0: missing local path shows error without blocking, preserves path.
            assert_eq!(app.panes[0].path(), &missing_local);
            assert!(app.panes[0].active_tab().error_text.is_some());
            assert_eq!(app.panes[0].tabs.tabs()[1].path, hidden_unc);
            // Pane 1: unreachable UNC path deferred lazily; network never touched at startup!
            assert_eq!(app.panes[1].path(), &unreachable_unc);
            assert!(app.panes[1].deferred_network);
            assert!(!app.panes[1].loading);
        });
        assert!(
            !network_touched.load(Ordering::Acquire),
            "startup must never touch network paths"
        );

        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// §7 integration test: create a folder containing lone surrogate `U+D800` via `CreateDirectoryW`,
    /// open it in a tab, save and restore the session, and verify the restored tab opens that same folder.
    #[test]
    fn session_restore_opens_folder_with_lone_surrogate_u_d800() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-d800-cfg", 0);
        let root_dir = TempDir::create("qx-d800-root", 0);
        let root_wp = WidePath::from_os_str(root_dir.0.as_os_str()).unwrap();
        let bad_name: Vec<u16> = "qx_"
            .encode_utf16()
            .chain([0xD800u16])
            .chain("_folder".encode_utf16())
            .collect();
        let bad_wp = root_wp.join_child(&bad_name);
        let bad_cstr = bad_wp.extended_cstr().unwrap();
        qx_win::file_ops::create_directory(&bad_cstr).unwrap();

        // Create a marker file inside the `U+D800` folder using handle-relative Win32 API.
        {
            let dir_h = qx_win::file_ops::open_existing_dir_follow(
                &bad_cstr,
                qx_win::file_ops::OpenAccess::DirCreateWrite,
                qx_win::file_ops::ShareMode::ReadWrite,
            )
            .unwrap();
            let marker_name: Vec<u16> = "surrogate_marker.txt".encode_utf16().collect();
            let _f = qx_win::file_ops::create_relative_file_exclusive(
                &dir_h,
                &marker_name,
                qx_win::file_ops::OpenAccess::FileReadWriteDelete,
                qx_win::file_ops::ShareMode::ReadWrite,
                false,
            )
            .unwrap();
        }

        let paths = ConfigPaths::in_dir(&cfg_dir.0);
        let before = qx_win::LiveCounters::snapshot();

        // Session 1: start at a normal folder, navigate to the `U+D800` folder (so snapshot differs
        // from baseline), and save session on exit.
        let dir_start = TempDir::create("qx-surrogate-start", 0);
        let start_wp = WidePath::from_os_str(dir_start.0.as_os_str()).unwrap();
        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![start_wp],
                    cli_override: true,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.config_pending && !a.panes[0].loading)
                })
            }));
            navigate_pane(0, bad_wp.clone(), true);
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.panes[0].loading && a.panes[0].view().len() == 1)
                })
            }));
            shutdown_main_window(main_win);
        }

        let raw_toml = std::fs::read_to_string(&paths.session_path).unwrap();
        assert!(
            raw_toml.contains("utf16"),
            "expected hex utf16 encoding in session.toml: {raw_toml}"
        );

        // Session 2: restore session and verify the tab opens the exact `U+D800` folder.
        {
            let main_win = create_main_window(
                StartupConfig {
                    cli_override: false,
                    config_paths: Some(paths),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        !a.config_pending
                            && a.panes[0].path().extended_utf16() == bad_wp.extended_utf16()
                            && !a.panes[0].loading
                            && a.panes[0].view().len() == 1
                    })
                })
            }));

            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert_eq!(
                    app.panes[0].path().extended_utf16(),
                    bad_wp.extended_utf16()
                );
                let entry = app.panes[0].listing().get(0).unwrap();
                assert_eq!(
                    String::from_utf16_lossy(app.panes[0].listing().name_utf16(entry)),
                    "surrogate_marker.txt"
                );
            });

            shutdown_main_window(main_win);
        }

        // Clean up the `U+D800` folder explicitly before `TempDir::drop`.
        if let Ok(h) = qx_win::file_ops::open_root_no_follow(
            &bad_cstr,
            qx_win::file_ops::OpenAccess::DirHoldDelete,
            qx_win::file_ops::ShareMode::ReadWrite,
            true,
        ) {
            let _ = qx_win::file_ops::delete_owned_dir_tree_by_handle(h);
        }

        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn folder_set_save_load_and_delete_round_trip() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-fset-cfg", 0);
        let dir_a = TempDir::create("qx-fset-a", 2);
        let dir_b = TempDir::create("qx-fset-b", 3);
        let dir_c = TempDir::create("qx-fset-c", 1);
        let path_a = WidePath::from_os_str(dir_a.0.as_os_str()).unwrap();
        let path_b = WidePath::from_os_str(dir_b.0.as_os_str()).unwrap();
        let path_c = WidePath::from_os_str(dir_c.0.as_os_str()).unwrap();
        let paths = ConfigPaths::in_dir(&cfg_dir.0);

        let before = qx_win::LiveCounters::snapshot();

        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::TwoSideBySide,
                    paths: vec![path_a.clone(), path_b.clone()],
                    cli_override: true,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.config_pending && a.panes.iter().all(|p| !p.loading))
                })
            }));

            open_tab_in_pane(0, Some(path_c.clone()));
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.panes[0].loading && a.panes[0].tabs.len() == 2)
                })
            }));

            assert!(save_current_folder_set("Work & Docs"));
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        !a.settings_save_in_flight && a.settings.folder_sets.len() == 1
                    })
                })
            }));
            assert!(paths.settings_path.is_file());

            // Change to 1 pane on dir_c, then load the saved folder set back.
            switch_layout(LayoutMode::Single);
            navigate_pane(0, path_c.clone(), false);
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
            }));

            assert!(load_folder_set_by_index(0));
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        a.layout.mode == LayoutMode::TwoSideBySide
                            && a.panes[..2].iter().all(|p| !p.loading)
                    })
                })
            }));

            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert_eq!(app.layout.mode, LayoutMode::TwoSideBySide);
                assert_eq!(app.panes[0].tabs.len(), 2);
                assert_eq!(app.panes[0].tabs.tabs()[0].path, path_a);
                assert_eq!(app.panes[0].tabs.tabs()[1].path, path_c);
                assert_eq!(app.panes[1].path(), &path_b);
            });

            // Delete the folder set and confirm persistence.
            assert!(delete_folder_set_by_index(0));
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        !a.settings_save_in_flight && a.settings.folder_sets.is_empty()
                    })
                })
            }));
            let reloaded = Settings::load(&paths.settings_path);
            assert!(reloaded.value.folder_sets.is_empty());

            shutdown_main_window(main_win);
        }

        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn session_newer_version_preserved_under_cli_override_and_disabled_restore() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir_cli = TempDir::create("qx-newer-cli-dir", 1);
        let dir_other = TempDir::create("qx-newer-other-dir", 1);
        let path_cli = WidePath::from_os_str(dir_cli.0.as_os_str()).unwrap();
        let path_other = WidePath::from_os_str(dir_other.0.as_os_str()).unwrap();
        let before = qx_win::LiveCounters::snapshot();

        // Mode A: explicit CLI path + layout (`cli_override = true`) with a newer-version session.
        // Closing with no session changes leaves session.toml untouched; closing after navigating
        // to a different folder moves the newer-version session aside before writing.
        {
            let cfg_dir = TempDir::create("qx-newer-cli-cfg", 0);
            let paths = ConfigPaths::in_dir(&cfg_dir.0);
            let newer_bytes = "version = 99\nfuture_key = \"cli-override-preserve\"\n";
            std::fs::write(&paths.session_path, newer_bytes).unwrap();

            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_cli.clone()],
                    cli_override: true,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.config_pending && !a.panes[0].loading)
                })
            }));
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(!app.session_snapshot_changed());
            });
            shutdown_main_window(main_win);
            assert_eq!(
                std::fs::read_to_string(&paths.session_path).unwrap(),
                newer_bytes,
                "unchanged CLI-override close must keep unloaded session.toml untouched"
            );
            assert!(!cfg_dir.0.join("session.toml.v99.bak").exists());

            // Now navigate to a different folder (snapshot differs from baseline) -> backup + save.
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_cli.clone()],
                    cli_override: true,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.config_pending && !a.panes[0].loading)
                })
            }));
            navigate_pane(0, path_other.clone(), true);
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
            }));
            shutdown_main_window(main_win);

            let aside = cfg_dir.0.join("session.toml.v99.bak");
            assert!(
                aside.is_file(),
                "newer-version session.toml must be moved aside before shutdown writes"
            );
            assert_eq!(
                std::fs::read_to_string(&aside).unwrap(),
                newer_bytes,
                "original bytes of newer-version session must survive under CLI override"
            );
        }

        // Mode B: `restore_session = false` in settings.toml with a newer-version session on disk.
        // Closing with no changes leaves session.toml untouched; closing after navigating to a
        // different folder moves the newer-version session aside before writing.
        {
            let cfg_dir = TempDir::create("qx-newer-norestore-cfg", 0);
            let paths = ConfigPaths::in_dir(&cfg_dir.0);
            let settings = Settings {
                restore_session: false,
                ..Settings::default()
            };
            settings.save(&paths.settings_path).unwrap();
            let newer_bytes = "version = 99\nfuture_key = \"disabled-restore-preserve\"\n";
            std::fs::write(&paths.session_path, newer_bytes).unwrap();

            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: Vec::new(),
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        !a.config_pending
                            && !a.settings.restore_session
                            && a.panes.iter().all(|p| !p.loading)
                    })
                })
            }));
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(!app.session_snapshot_changed());
            });
            shutdown_main_window(main_win);
            assert_eq!(
                std::fs::read_to_string(&paths.session_path).unwrap(),
                newer_bytes,
                "unchanged close with restore_session = false must keep session.toml untouched"
            );
            assert!(!cfg_dir.0.join("session.toml.v99.bak").exists());

            // Now navigate to a different folder (snapshot differs from baseline) -> backup + save.
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: Vec::new(),
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        !a.config_pending
                            && !a.settings.restore_session
                            && a.panes.iter().all(|p| !p.loading)
                    })
                })
            }));
            navigate_pane(0, path_other, true);
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
            }));
            shutdown_main_window(main_win);

            let aside = cfg_dir.0.join("session.toml.v99.bak");
            assert!(
                aside.is_file(),
                "newer-version session.toml must be moved aside when restore_session = false after a change"
            );
            assert_eq!(
                std::fs::read_to_string(&aside).unwrap(),
                newer_bytes,
                "original bytes of newer-version session must survive when restore_session = false"
            );
        }

        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn failed_folder_set_save_leaves_live_settings_and_menu_consistent() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-tx-fset-cfg", 0);
        let dir_a = TempDir::create("qx-tx-fset-a", 1);
        let path_a = WidePath::from_os_str(dir_a.0.as_os_str()).unwrap();
        let paths = ConfigPaths::in_dir(&cfg_dir.0);

        let mut initial = Settings::default();
        for name in ["Alpha", "Beta"] {
            assert!(initial.upsert_folder_set(FolderSet {
                name: name.into(),
                layout: LayoutMode::Single,
                split_x: 0.5,
                split_y: 0.5,
                panes: vec![FolderSetPane {
                    tabs: vec![path_a.clone()],
                    active_tab: 0,
                }],
            }));
        }
        initial.save(&paths.settings_path).unwrap();
        let initial_bytes = std::fs::read(&paths.settings_path).unwrap();

        let fail_writes = Arc::new(AtomicBool::new(true));
        let fail_flag = Arc::clone(&fail_writes);
        let config_hooks = qx_core::config_worker::ConfigTestHooks {
            read_hook: None,
            write_hook: Some(Arc::new(move |_| {
                if fail_flag.load(Ordering::Acquire) {
                    Err(qx_core::Error::Config(
                        "simulated settings save failure".into(),
                    ))
                } else {
                    Ok(())
                }
            })),
            ..Default::default()
        };

        let before = qx_win::LiveCounters::snapshot();
        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_a.clone()],
                    cli_override: true,
                    config_paths: Some(paths.clone()),
                    config_hooks,
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            let main_hwnd = main_win.hwnd();

            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.config_pending && a.panes.iter().all(|p| !p.loading))
                })
            }));

            // Verify initial live settings and menu items match.
            assert_eq!(
                qx_win::user::menu_item_text_by_command(main_hwnd, CMD_FOLDER_SET_LOAD_BASE as u32)
                    .as_deref(),
                Some("Alpha")
            );
            assert_eq!(
                qx_win::user::menu_item_text_by_command(
                    main_hwnd,
                    (CMD_FOLDER_SET_LOAD_BASE + 1) as u32
                )
                .as_deref(),
                Some("Beta")
            );

            // 1. Failed upsert must NOT mutate live settings or menu.
            assert!(save_current_folder_set("Gamma"));
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.settings_save_in_flight))
            }));
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                let names: Vec<&str> = app
                    .settings
                    .folder_sets
                    .iter()
                    .map(|f| f.name.as_str())
                    .collect();
                assert_eq!(names, vec!["Alpha", "Beta"]);
                assert!(app.file_op_banner.is_visible());
            });
            assert_eq!(
                qx_win::user::menu_item_text_by_command(
                    main_hwnd,
                    (CMD_FOLDER_SET_LOAD_BASE + 2) as u32
                ),
                None
            );

            // 2. Failed delete must NOT remove from live settings or shift menu indices.
            assert!(delete_folder_set_by_index(0));
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.settings_save_in_flight))
            }));
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                let names: Vec<&str> = app
                    .settings
                    .folder_sets
                    .iter()
                    .map(|f| f.name.as_str())
                    .collect();
                assert_eq!(names, vec!["Alpha", "Beta"]);
            });
            assert_eq!(
                qx_win::user::menu_item_text_by_command(main_hwnd, CMD_FOLDER_SET_LOAD_BASE as u32)
                    .as_deref(),
                Some("Alpha")
            );
            assert_eq!(
                qx_win::user::menu_item_text_by_command(
                    main_hwnd,
                    (CMD_FOLDER_SET_LOAD_BASE + 1) as u32
                )
                .as_deref(),
                Some("Beta")
            );
            assert_eq!(std::fs::read(&paths.settings_path).unwrap(), initial_bytes);

            shutdown_main_window(main_win);
        }

        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn startup_with_nul_folder_set_name_succeeds_and_loads_valid_siblings() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-nul-menu-cfg", 0);
        let dir_a = TempDir::create("qx-nul-menu-a", 1);
        let path_a = WidePath::from_os_str(dir_a.0.as_os_str()).unwrap();
        let paths = ConfigPaths::in_dir(&cfg_dir.0);

        let raw = format!(
            "version = 1\n\n\
             [[folder_sets]]\n\
             name = \"Bad\\u0000Menu\"\n\
             layout = \"single\"\n\
             panes = [{{ active_tab = 0, tabs = [\"{}\"] }}]\n\n\
             [[folder_sets]]\n\
             name = \"Valid Set\"\n\
             layout = \"single\"\n\
             panes = [{{ active_tab = 0, tabs = [\"{}\"] }}]\n",
            dir_a.0.to_string_lossy().replace('\\', "\\\\"),
            dir_a.0.to_string_lossy().replace('\\', "\\\\"),
        );
        std::fs::write(&paths.settings_path, &raw).unwrap();

        let before = qx_win::LiveCounters::snapshot();
        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_a],
                    cli_override: true,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            let main_hwnd = main_win.hwnd();

            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.config_pending && a.panes.iter().all(|p| !p.loading))
                })
            }));

            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(app.settings_write_protected);
                let names: Vec<&str> = app
                    .settings
                    .folder_sets
                    .iter()
                    .map(|f| f.name.as_str())
                    .collect();
                assert_eq!(names, vec!["Valid Set"]);
            });
            assert_eq!(
                qx_win::user::menu_item_text_by_command(main_hwnd, CMD_FOLDER_SET_LOAD_BASE as u32)
                    .as_deref(),
                Some("Valid Set")
            );
            assert_eq!(std::fs::read_to_string(&paths.settings_path).unwrap(), raw);

            shutdown_main_window(main_win);
        }

        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn stalled_config_io_does_not_block_startup_applies_when_ready_and_exits_bounded() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir_a = TempDir::create("qx-stall-cfg-a", 1);
        let dir_b = TempDir::create("qx-stall-cfg-b", 1);
        let path_a = WidePath::from_os_str(dir_a.0.as_os_str()).unwrap();
        let path_b = WidePath::from_os_str(dir_b.0.as_os_str()).unwrap();
        let before = qx_win::LiveCounters::snapshot();

        // Part A: stalled startup config read returns immediately on defaults, then applies real
        // settings + restored session once the read completes.
        {
            let cfg_dir = TempDir::create("qx-stall-cfg-apply", 0);
            let paths = ConfigPaths::in_dir(&cfg_dir.0);

            let mut settings = Settings {
                lang: qx_core::Lang::Ko,
                restore_session: true,
                ..Settings::default()
            };
            assert!(settings.upsert_folder_set(FolderSet {
                name: "Remote Set".into(),
                layout: LayoutMode::Single,
                split_x: 0.5,
                split_y: 0.5,
                panes: vec![FolderSetPane {
                    tabs: vec![path_a.clone()],
                    active_tab: 0,
                }],
            }));
            settings.save(&paths.settings_path).unwrap();

            let session = SessionState {
                layout: LayoutMode::TwoSideBySide,
                split_x: 0.42,
                split_y: 0.5,
                active_pane: 0,
                window: None,
                panes: vec![
                    SessionPane {
                        tabs: vec![SessionTab {
                            path: path_a.clone(),
                            sort: qx_core::SortSpec::default(),
                        }],
                        active_tab: 0,
                        columns: ColumnWidths::default(),
                    },
                    SessionPane {
                        tabs: vec![SessionTab {
                            path: path_b.clone(),
                            sort: qx_core::SortSpec::default(),
                        }],
                        active_tab: 0,
                        columns: ColumnWidths::default(),
                    },
                ],
            };
            session.save(&paths.session_path).unwrap();

            let gate = Arc::new((Mutex::new(false), Condvar::new()));
            let gate_hook = Arc::clone(&gate);
            let config_hooks = qx_core::config_worker::ConfigTestHooks {
                read_hook: Some(Arc::new(move |_| {
                    let (lock, cvar) = &*gate_hook;
                    let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !*open {
                        open = cvar.wait(open).unwrap_or_else(|e| e.into_inner());
                    }
                    Ok(())
                })),
                ..Default::default()
            };

            let t0 = Instant::now();
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: Vec::new(),
                    cli_override: false,
                    config_paths: Some(paths),
                    config_hooks,
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            let startup_elapsed = t0.elapsed();
            assert!(
                startup_elapsed < Duration::from_secs(1),
                "stalled config read blocked startup for {startup_elapsed:?}"
            );
            let main_hwnd = main_win.hwnd();

            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(app.config_pending);
                assert_eq!(app.settings.lang, qx_core::Lang::En);
                assert!(app.settings.folder_sets.is_empty());
            });

            // Unblock the config read and verify settings, menu, and session apply asynchronously.
            {
                let (lock, cvar) = &*gate;
                *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                cvar.notify_all();
            }
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        !a.config_pending
                            && a.layout.mode == LayoutMode::TwoSideBySide
                            && a.panes.len() >= 2
                            && a.panes[..2].iter().all(|p| !p.loading)
                    })
                })
            }));

            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert_eq!(app.settings.lang, qx_core::Lang::Ko);
                assert_eq!(app.settings.folder_sets.len(), 1);
                assert_eq!(app.settings.folder_sets[0].name, "Remote Set");
                assert_eq!(app.panes[0].path(), &path_a);
                assert_eq!(app.panes[1].path(), &path_b);
            });
            assert_eq!(
                qx_win::user::menu_item_text_by_command(main_hwnd, CMD_FOLDER_SET_LOAD_BASE as u32)
                    .as_deref(),
                Some("Remote Set")
            );

            shutdown_main_window(main_win);
        }

        // Part B: config I/O stays stalled through shutdown -> bounded exit, skips session write.
        {
            let cfg_dir = TempDir::create("qx-stall-cfg-exit", 0);
            let paths = ConfigPaths::in_dir(&cfg_dir.0);

            let gate = Arc::new((Mutex::new(false), Condvar::new()));
            let gate_hook = Arc::clone(&gate);
            let config_hooks = qx_core::config_worker::ConfigTestHooks {
                read_hook: Some(Arc::new(move |_| {
                    let (lock, cvar) = &*gate_hook;
                    let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !*open {
                        open = cvar.wait(open).unwrap_or_else(|e| e.into_inner());
                    }
                    Ok(())
                })),
                ..Default::default()
            };

            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_a],
                    cli_override: true,
                    config_paths: Some(paths.clone()),
                    config_shutdown_timeout: Duration::from_millis(120),
                    config_hooks,
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            let t_close = Instant::now();
            shutdown_main_window(main_win);
            let close_elapsed = t_close.elapsed();
            assert!(
                close_elapsed < Duration::from_secs(1),
                "shutdown hung on stalled config I/O: {close_elapsed:?}"
            );
            assert!(
                !paths.session_path.exists(),
                "session.toml write must be skipped when config I/O is stalled during shutdown"
            );

            // Release the stalled hook so the detached worker exits and counters return to baseline.
            {
                let (lock, cvar) = &*gate;
                *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                cvar.notify_all();
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && qx_win::LiveCounters::snapshot() != before {
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn late_deferred_unc_restore_ignores_stale_local_completion_and_watch_events() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-late-unc-cfg", 0);
        let local_dir = TempDir::create("qx-late-unc-local", 3);
        let local_path = WidePath::from_os_str(local_dir.0.as_os_str()).unwrap();
        let unc_path = WidePath::from_str_path(r"\\qx-late-deferred.invalid\share").unwrap();
        let paths = ConfigPaths::in_dir(&cfg_dir.0);

        let session = SessionState {
            layout: LayoutMode::Single,
            split_x: 0.5,
            split_y: 0.5,
            active_pane: 0,
            window: None,
            panes: vec![SessionPane {
                tabs: vec![SessionTab {
                    path: unc_path.clone(),
                    sort: qx_core::SortSpec::default(),
                }],
                active_tab: 0,
                columns: ColumnWidths::default(),
            }],
        };
        session.save(&paths.session_path).unwrap();

        let cfg_gate = Arc::new((Mutex::new(false), Condvar::new()));
        let cfg_gate_hook = Arc::clone(&cfg_gate);
        let config_hooks = qx_core::config_worker::ConfigTestHooks {
            read_hook: Some(Arc::new(move |_| {
                let (lock, cvar) = &*cfg_gate_hook;
                let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*open {
                    open = cvar.wait(open).unwrap_or_else(|e| e.into_inner());
                }
                Ok(())
            })),
            ..Default::default()
        };

        let io_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let io_gate = Arc::new((Mutex::new(false), Condvar::new()));
        let io_entered_c = Arc::clone(&io_entered);
        let io_gate_c = Arc::clone(&io_gate);
        let network_touched = Arc::new(AtomicBool::new(false));
        let net_flag = Arc::clone(&network_touched);

        let open_hook: qx_core::io_pool::OpenHook = Arc::new(move |path, _cancel| {
            if path.is_network() {
                net_flag.store(true, Ordering::Release);
                return None;
            }
            {
                let (lock, cvar) = &*io_entered_c;
                *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                cvar.notify_all();
            }
            let (lock, cvar) = &*io_gate_c;
            let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*open {
                open = cvar.wait(open).unwrap_or_else(|e| e.into_inner());
            }
            None
        });

        let before = qx_win::LiveCounters::snapshot();
        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![local_path],
                    cli_override: false,
                    config_paths: Some(paths),
                    io_hooks: qx_core::io_pool::IoTestHooks {
                        open_hook: Some(open_hook),
                        ..Default::default()
                    },
                    config_hooks,
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            // Wait until the placeholder local load has armed its watch and paused before enum.
            {
                let (lock, cvar) = &*io_entered;
                let mut started = lock.lock().unwrap();
                while !*started {
                    started = cvar.wait(started).unwrap();
                }
            }

            // Trigger a real filesystem change in `local_dir` (queues a WatchEvent for gen 1)
            // and release the placeholder local enum (queues a LoadEvent::Complete for gen 1).
            std::fs::write(local_dir.0.join("late_trigger.txt"), b"change").unwrap();
            {
                let (lock, cvar) = &*io_gate;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
            // Allow the worker threads to enqueue both the local completion and the watch event
            // BEFORE we run `drain_config_events` (do NOT pump the UI queue yet!).
            std::thread::sleep(Duration::from_millis(120));

            // Release the config read and apply the late deferred UNC restore directly while the
            // stale local completion and watch event are sitting in their queues.
            {
                let (lock, cvar) = &*cfg_gate;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                drain_config_events();
                let ready = APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.config_pending));
                if ready {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }

            // Now deliver the stale local completion and stale watch event.
            drain_io_events();
            drain_watch_events();
            pump_pending_messages();
            std::thread::sleep(Duration::from_millis(60));
            drain_io_events();
            drain_watch_events();
            pump_pending_messages();

            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(!app.config_pending);
                assert_eq!(app.panes[0].path(), &unc_path);
                assert!(app.panes[0].deferred_network);
                assert!(!app.panes[0].loading);
                assert_eq!(
                    app.panes[0].view().len(),
                    0,
                    "stale local completion must never populate a restored deferred UNC tab"
                );
                assert!(app.panes[0].watch.is_none());
                assert!(app.panes[0].pending_watch_names.is_empty());
                assert!(!app.panes[0].pending_watch_full_refresh);
            });
            assert!(
                !network_touched.load(Ordering::Acquire),
                "stale watch or completion must never trigger I/O on a deferred UNC path"
            );

            shutdown_main_window(main_win);
        }

        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// Holds `APP` borrowed (as a Win32 call that pumps would) while every queued `msg` for
    /// `hwnd` is dispatched; keeps pumping until `msg` has been quiet for `quiet` after the first.
    /// Returns how many were dispatched.
    fn dispatch_while_app_borrowed(
        hwnd: HWND,
        msg: u32,
        before_pump: impl FnOnce(),
        quiet: Duration,
    ) -> usize {
        APP.with_borrow_mut(|_| {
            before_pump();
            let (start, mut last, mut n) = (Instant::now(), Instant::now(), 0);
            while start.elapsed() < Duration::from_secs(10) && (n == 0 || last.elapsed() < quiet) {
                let mut m = MSG::default();
                // SAFETY: standard filtered pump of our own window's message.
                if unsafe { PeekMessageW(&mut m, Some(hwnd), msg, msg, PM_REMOVE) }.as_bool() {
                    // SAFETY: dispatching a message just removed from this thread's queue.
                    unsafe { DispatchMessageW(&m) };
                    n += 1;
                    last = Instant::now();
                } else {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            n
        })
    }

    fn is_window(hwnd: HWND) -> bool {
        // SAFETY: `IsWindow` accepts any handle value.
        unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(hwnd)) }.as_bool()
    }

    /// `WM_CLOSE` while `APP` is borrowed is deferred, then closes through the normal path: the
    /// changed session is saved, the window is destroyed once and the loop is told to quit once.
    #[test]
    fn close_while_app_borrowed_saves_session_destroys_once_and_quits_once() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-busy-close-cfg", 0);
        let dir = TempDir::create("qx-busy-close", 1);
        let paths = ConfigPaths::in_dir(&cfg_dir.0);
        let before = qx_win::LiveCounters::snapshot();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::Single,
                paths: vec![WidePath::from_os_str(dir.0.as_os_str()).unwrap()],
                cli_override: false,
                config_paths: Some(paths.clone()),
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref()
                    .is_some_and(|a| !a.config_pending && !a.panes[0].loading)
            })
        }));
        switch_layout(LayoutMode::TwoSideBySide);
        pump_pending_messages();
        let hwnd = main_win.hwnd();
        MAIN_DESTROYS.set(0);

        APP.with_borrow_mut(|_| {
            // SAFETY: our own window; `WM_CLOSE` carries no pointers.
            let r = unsafe { SendMessageW(hwnd, WM_CLOSE, None, None) };
            assert_eq!(r, LRESULT(0));
        });
        assert!(
            is_window(hwnd),
            "a close under a borrow must be deferred, not executed"
        );
        assert_eq!(MAIN_DESTROYS.get(), 0);

        let mut quits = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut gone_at = None;
        while Instant::now() < deadline
            && gone_at.is_none_or(|t: Instant| t.elapsed() < Duration::from_millis(200))
        {
            let mut m = MSG::default();
            // SAFETY: standard non-blocking pump that also observes `WM_QUIT`.
            while unsafe { PeekMessageW(&mut m, None, 0, 0, PM_REMOVE) }.as_bool() {
                if m.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                    quits += 1;
                } else {
                    // SAFETY: dispatching a message just removed from this thread's queue.
                    unsafe { DispatchMessageW(&m) };
                }
            }
            if gone_at.is_none() && !is_window(hwnd) {
                gone_at = Some(Instant::now());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!is_window(hwnd), "the deferred close never ran");
        assert_eq!(
            MAIN_DESTROYS.get(),
            1,
            "the main window must be destroyed exactly once"
        );
        assert_eq!(
            quits, 1,
            "the message loop must be told to quit exactly once"
        );
        assert_eq!(REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed), 1);
        let saved = SessionState::load(&paths.session_path);
        assert!(saved.existed, "the changed session was not saved");
        assert_eq!(saved.value.layout, LayoutMode::TwoSideBySide);

        shutdown_main_window(main_win);
        assert_eq!(MAIN_DESTROYS.get(), 1);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// The file-op worker's wake for a conflict prompt is dispatched while `APP` is borrowed and
    /// nothing wakes the UI again (the worker waits for the answer): the prompt is still shown.
    #[test]
    fn file_op_prompt_woken_while_app_borrowed_is_still_shown_and_answered() {
        thread_local! {
            static PROMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        }
        fn overwrite(prompt: &FileOpPrompt) -> PromptReply {
            assert!(matches!(prompt, FileOpPrompt::Conflict { .. }));
            PROMPTS.set(PROMPTS.get() + 1);
            PromptReply::Conflict(qx_core::file_ops::ConflictDecision {
                choice: qx_core::file_ops::ConflictChoice::Overwrite,
                apply_to_all: false,
            })
        }

        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = TempDir::create("qx-busy-prompt", 0);
        let (src, dst) = (root.0.join("src"), root.0.join("dst"));
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&dst).unwrap();
        std::fs::write(src.join("a.txt"), b"new").unwrap();
        std::fs::write(dst.join("a.txt"), b"old").unwrap();
        let wp_src = WidePath::from_os_str(src.as_os_str()).unwrap();
        let wp_dst = WidePath::from_os_str(dst.as_os_str()).unwrap();
        let before = qx_win::LiveCounters::snapshot();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::TwoSideBySide,
                paths: vec![wp_src.clone(), wp_dst.clone()],
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref()
                    .is_some_and(|a| a.panes.iter().all(|p| !p.loading))
            })
        }));
        PROMPTS.set(0);
        ANSWER_PROMPT.set(Some(overwrite));

        submit_file_op(FileOpRequest::Copy {
            items: vec![(wp_src, "a.txt".encode_utf16().collect())],
            dst_dir: wp_dst,
        });
        let wakes = dispatch_while_app_borrowed(
            main_win.hwnd(),
            WM_APP_FILEOP,
            || {},
            Duration::from_millis(500),
        );
        assert!(wakes > 0, "the worker never woke the UI");
        assert_eq!(PROMPTS.get(), 0, "nothing may run while APP is borrowed");
        assert_eq!(REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed), wakes);

        assert!(
            wait_until(Duration::from_secs(10), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| a.file_op_completions >= 1))
            }),
            "the deferred prompt was never shown, so the worker never got its reply"
        );
        assert_eq!(PROMPTS.get(), 1);
        assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"new");
        ANSWER_PROMPT.set(None);
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// The startup config load completes while `APP` is borrowed and its only wake is dispatched
    /// then: it still applies (`config_pending` clears), a resize then is re-read, and
    /// a later close saves the changed session.
    #[test]
    fn startup_config_woken_while_app_borrowed_still_applies_and_close_saves() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-busy-config-cfg", 0);
        let dir = TempDir::create("qx-busy-config", 1);
        let paths = ConfigPaths::in_dir(&cfg_dir.0);
        let before = qx_win::LiveCounters::snapshot();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_hook = Arc::clone(&gate);
        let config_hooks = qx_core::config_worker::ConfigTestHooks {
            read_hook: Some(Arc::new(move |_| {
                let (lock, cvar) = &*gate_hook;
                let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*open {
                    open = cvar.wait(open).unwrap_or_else(|e| e.into_inner());
                }
                Ok(())
            })),
            ..Default::default()
        };
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::Single,
                paths: vec![WidePath::from_os_str(dir.0.as_os_str()).unwrap()],
                cli_override: false,
                config_paths: Some(paths.clone()),
                config_hooks,
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();
        let hwnd = main_win.hwnd();
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().config_pending));

        let wakes = dispatch_while_app_borrowed(
            hwnd,
            WM_APP_CONFIG,
            || {
                let (lock, cvar) = &*gate;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
                // A real resize: its `WM_SIZE` is re-read from the current size by the drain.
                qx_win::user::set_window_bounds(
                    hwnd,
                    RECT {
                        left: 40,
                        top: 40,
                        right: 40 + 700,
                        bottom: 40 + 500,
                    },
                );
            },
            Duration::from_millis(300),
        );
        assert!(wakes > 0, "the config worker never woke the UI");
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().config_pending));
        assert!(REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed) > wakes);

        assert!(
            wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.config_pending && !a.panes[0].loading)
                })
            }),
            "the deferred config completion was never applied"
        );
        assert_eq!(
            APP.with_borrow(|s| s.as_ref().unwrap().client_w),
            get_client_rect(hwnd).right,
            "the size change under the borrow was lost"
        );
        switch_layout(LayoutMode::TwoSideBySide);
        pump_pending_messages();
        shutdown_main_window(main_win);
        let saved = SessionState::load(&paths.session_path);
        assert!(
            saved.existed,
            "close after the deferred config load did not save"
        );
        assert_eq!(saved.value.layout, LayoutMode::TwoSideBySide);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    fn count_quits_while_pumping(for_how_long: Duration) -> usize {
        let mut quits = 0;
        let deadline = Instant::now() + for_how_long;
        while Instant::now() < deadline {
            let mut m = MSG::default();
            // SAFETY: standard non-blocking pump that also observes `WM_QUIT`.
            while unsafe { PeekMessageW(&mut m, None, 0, 0, PM_REMOVE) }.as_bool() {
                if m.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                    quits += 1;
                } else {
                    // SAFETY: dispatching a message just removed from this thread's queue.
                    unsafe { DispatchMessageW(&m) };
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        quits
    }

    fn lp_xy(x: i32, y: i32) -> LPARAM {
        LPARAM(((y as u16 as isize) << 16) | x as u16 as isize)
    }

    fn capture_holder() -> HWND {
        // SAFETY: `GetCapture` has no preconditions.
        unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetCapture() }
    }

    fn send(hwnd: HWND, msg: u32, wp: usize, lp: LPARAM) {
        // SAFETY: our own window; mouse messages carry no pointers.
        unsafe { SendMessageW(hwnd, msg, Some(WPARAM(wp)), Some(lp)) };
    }

    /// Two panes side by side: pane 0 lists two files, pane 1 one folder `sub`.
    fn two_pane_gesture_window(tag: &str) -> (TempDir, TempDir, OwnedWindow, HWND, HWND, HWND) {
        let src = TempDir::create(&format!("{tag}-src"), 2);
        let dst = TempDir::create(&format!("{tag}-dst"), 0);
        std::fs::create_dir(dst.0.join("sub")).unwrap();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::TwoSideBySide,
                paths: vec![
                    WidePath::from_os_str(src.0.as_os_str()).unwrap(),
                    WidePath::from_os_str(dst.0.as_os_str()).unwrap(),
                ],
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref().is_some_and(|a| {
                    a.panes[..2]
                        .iter()
                        .all(|p| !p.loading && !p.view().is_empty())
                })
            })
        }));
        let (main, p0, p1) = APP.with_borrow(|s| {
            let a = s.as_ref().unwrap();
            (a.main_hwnd, a.panes[0].hwnd(), a.panes[1].hwnd())
        });
        (src, dst, main_win, main, p0, p1)
    }

    /// Delivers a button-up while `APP` is borrowed (it is dropped), then lets the drain run.
    /// Delivers a button-up while `APP` is borrowed (it is dropped), then, before any drain
    /// can run, a mouse move to `late` and a button-up there, synchronously: the cancel must
    /// already have happened, so neither may resize, retarget or drop.
    fn drop_button_up_then_late_input(
        hwnd: HWND,
        pt: LPARAM,
        late: LPARAM,
        done: impl Fn() -> bool,
    ) {
        APP.with_borrow_mut(|_| send(hwnd, WM_LBUTTONUP, 0, pt));
        assert!(
            done() && capture_holder().is_invalid(),
            "the gesture was not cancelled, and its capture released, as the borrow ended"
        );
        send(hwnd, WM_MOUSEMOVE, 1, late);
        send(hwnd, WM_LBUTTONUP, 0, late);
        wait_until(Duration::from_millis(200), || false);
        assert!(done() && capture_holder().is_invalid());
        assert_eq!(REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed), 1);
    }

    /// A splitter drag whose button-up is dropped under a borrow ends: the layout keeps the
    /// position it was dragged to, capture is released, and the next move resizes nothing.
    #[test]
    fn splitter_drag_with_button_up_dropped_while_app_borrowed_is_cancelled() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let (_src, _dst, main_win, main, _, _) = two_pane_gesture_window("qx-busy-split");
        let (sx, sy, w) = APP.with_borrow(|s| {
            let app = s.as_ref().unwrap();
            let geom =
                app.layout
                    .compute(app.client_w, app.pane_area_height(), app.theme.splitter_px);
            let vs = geom
                .splitters
                .iter()
                .find(|sp| sp.axis == SplitterAxis::Vertical)
                .unwrap();
            (
                (vs.rect.left + vs.rect.right) / 2,
                vs.rect.top + 10,
                app.client_w,
            )
        });
        send(main, WM_LBUTTONDOWN, 1, lp_xy(sx, sy));
        send(main, WM_MOUSEMOVE, 1, lp_xy(w * 3 / 10, sy));
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().dragging_splitter.is_some()));
        assert_eq!(capture_holder(), main);
        let split = APP.with_borrow(|s| s.as_ref().unwrap().layout.split_x);
        assert!(split < 0.4, "the drag moved the splitter (got {split})");

        drop_button_up_then_late_input(main, lp_xy(w * 3 / 10, sy), lp_xy(w * 7 / 10, sy), || {
            APP.with_borrow(|s| s.as_ref().unwrap().dragging_splitter.is_none())
        });
        assert_eq!(
            APP.with_borrow(|s| s.as_ref().unwrap().layout.split_x),
            split,
            "a move after the cancelled drag resized the panes (30% -> 70%)"
        );
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// A column-divider drag whose button-up is dropped under a borrow ends: the widths stay
    /// as dragged, capture is released, and the next move changes no width.
    #[test]
    fn column_divider_drag_with_button_up_dropped_while_app_borrowed_is_cancelled() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let (_src, _dst, main_win, _, p0, _) = two_pane_gesture_window("qx-busy-col");
        let (x, y) = APP.with_borrow(|s| {
            let app = s.as_ref().unwrap();
            let pane = &app.panes[0];
            let y = (app.theme.nav_bottom + app.theme.header_height) / 2;
            let x = (0..pane.client_w)
                .find(|&x| {
                    pane.hit_test(x, y, &app.theme) == PaneHit::ColumnDivider(SortColumn::Size)
                })
                .expect("a Size column divider");
            (x, y)
        });
        let widths = || APP.with_borrow(|s| s.as_ref().unwrap().panes[0].column_widths);
        let start = widths();
        send(p0, WM_LBUTTONDOWN, 1, lp_xy(x, y));
        send(p0, WM_MOUSEMOVE, 1, lp_xy(x - 40, y));
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().dragging_col.is_some()));
        assert_eq!(capture_holder(), p0);
        let dragged = widths();
        assert_ne!(dragged, start, "the drag widened the column");

        drop_button_up_then_late_input(p0, lp_xy(x - 40, y), lp_xy(x - 90, y), || {
            APP.with_borrow(|s| s.as_ref().unwrap().dragging_col.is_none())
        });
        assert_eq!(
            widths(),
            dragged,
            "a move after the cancelled drag resized a column"
        );
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// A file drag whose button-up is dropped under a borrow ends with no drop: no file moves,
    /// the drop target and drag state are cleared, capture is released, and the next move
    /// highlights no target.
    #[test]
    fn file_drag_with_button_up_dropped_while_app_borrowed_commits_no_drop() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let (src, dst, main_win, _, p0, p1) = two_pane_gesture_window("qx-busy-filedrag");
        let row0 = |i: usize| {
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                let pane = &app.panes[i];
                (0..pane.client_h)
                    .find(|&y| pane.hit_test(20, y, &app.theme) == PaneHit::Row(0))
                    .expect("row 0")
            })
        };
        let (y0, y1) = (row0(0), row0(1));
        // Pane 1's `sub` row, in pane 0's client coordinates (the drag tracks with capture).
        let over_sub = screen_to_client(p0, client_to_screen(p1, POINT { x: 20, y: y1 }));
        let highlights = || {
            APP.with_borrow(|s| {
                s.as_ref()
                    .unwrap()
                    .panes
                    .iter()
                    .map(|p| p.drop_highlight)
                    .collect::<Vec<_>>()
            })
        };
        send(p0, WM_LBUTTONDOWN, 1, lp_xy(20, y0));
        send(p0, WM_MOUSEMOVE, 1, lp_xy(over_sub.x, over_sub.y));
        assert!(APP.with_borrow(|s| {
            s.as_ref()
                .unwrap()
                .drag
                .as_ref()
                .is_some_and(|d| d.active && d.target_dir.is_some())
        }));
        assert_eq!(
            highlights()[1],
            Some(Some(0)),
            "pane 1's folder is the drop target"
        );
        assert_eq!(capture_holder(), p0);

        DROPS_COMMITTED.set(0);
        let at_sub = lp_xy(over_sub.x, over_sub.y);
        drop_button_up_then_late_input(p0, at_sub, at_sub, || {
            APP.with_borrow(|s| s.as_ref().unwrap().drag.is_none())
        });
        assert_eq!(DROPS_COMMITTED.get(), 0, "a late button-up queued the drop");
        assert!(
            highlights().iter().all(Option::is_none),
            "drop target left highlighted"
        );
        send(p0, WM_MOUSEMOVE, 0, lp_xy(over_sub.x, over_sub.y + 1));
        assert!(
            highlights().iter().all(Option::is_none),
            "a move updated a drop target"
        );
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().drag.is_none()));
        wait_until(Duration::from_millis(300), || false);
        assert_eq!(
            std::fs::read_dir(&src.0).unwrap().count(),
            2,
            "a drop was committed"
        );
        assert_eq!(std::fs::read_dir(dst.0.join("sub")).unwrap().count(), 0);
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// A point on pane `i`'s Size column divider, in that pane's client coordinates.
    fn size_divider_of(i: usize) -> (i32, i32) {
        APP.with_borrow(|s| {
            let app = s.as_ref().unwrap();
            let pane = &app.panes[i];
            let y = (app.theme.nav_bottom + app.theme.header_height) / 2;
            let x = (0..pane.client_w)
                .find(|&x| {
                    pane.hit_test(x, y, &app.theme) == PaneHit::ColumnDivider(SortColumn::Size)
                })
                .expect("a Size column divider");
            (x, y)
        })
    }

    /// A point on the vertical splitter, and the main window's client width.
    fn vertical_splitter_point() -> (i32, i32, i32) {
        APP.with_borrow(|s| {
            let app = s.as_ref().unwrap();
            let geom =
                app.layout
                    .compute(app.client_w, app.pane_area_height(), app.theme.splitter_px);
            let vs = geom
                .splitters
                .iter()
                .find(|sp| sp.axis == SplitterAxis::Vertical)
                .unwrap();
            (
                (vs.rect.left + vs.rect.right) / 2,
                vs.rect.top + 10,
                app.client_w,
            )
        })
    }

    fn widths_of(i: usize) -> qx_core::config::ColumnWidths {
        APP.with_borrow(|s| s.as_ref().unwrap().panes[i].column_widths)
    }

    /// Capture moving from one gesture to a new one ends only the old gesture: a column drag
    /// started while a splitter drag holds capture keeps the pane's capture and resizes, and so
    /// do a splitter drag started during a column drag and a column drag in another pane.
    #[test]
    fn new_gesture_taking_capture_from_an_active_one_keeps_it() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let (_src, _dst, main_win, main, p0, p1) = two_pane_gesture_window("qx-gesture-xfer");
        let (sx, sy, w) = vertical_splitter_point();
        let (dx, dy) = size_divider_of(0);
        let app = |f: &dyn Fn(&App) -> bool| APP.with_borrow(|s| f(s.as_ref().unwrap()));

        // Splitter drag, then a column drag in pane 0.
        send(main, WM_LBUTTONDOWN, 1, lp_xy(sx, sy));
        assert_eq!(capture_holder(), main);
        let start = widths_of(0);
        send(p0, WM_LBUTTONDOWN, 1, lp_xy(dx, dy));
        assert!(
            app(&|a| a.dragging_splitter.is_none()),
            "the splitter drag did not end"
        );
        assert!(app(&|a| a.dragging_col.is_some()));
        assert_eq!(capture_holder(), p0, "the column drag lost its capture");
        send(p0, WM_MOUSEMOVE, 1, lp_xy(dx - 40, dy));
        assert_ne!(widths_of(0), start, "the column drag did not resize");
        send(p0, WM_LBUTTONUP, 0, lp_xy(dx - 40, dy));
        assert!(capture_holder().is_invalid());

        // Column drag in pane 0, then a splitter drag.
        let (dx, dy) = size_divider_of(0);
        let split = APP.with_borrow(|s| s.as_ref().unwrap().layout.split_x);
        send(p0, WM_LBUTTONDOWN, 1, lp_xy(dx, dy));
        assert_eq!(capture_holder(), p0);
        send(main, WM_LBUTTONDOWN, 1, lp_xy(sx, sy));
        assert!(
            app(&|a| a.dragging_col.is_none()),
            "the column drag did not end"
        );
        assert!(app(&|a| a.dragging_splitter.is_some()));
        assert_eq!(capture_holder(), main, "the splitter drag lost its capture");
        send(main, WM_MOUSEMOVE, 1, lp_xy(w * 3 / 10, sy));
        assert_ne!(
            APP.with_borrow(|s| s.as_ref().unwrap().layout.split_x),
            split,
            "the splitter drag did not move the splitter"
        );
        send(main, WM_LBUTTONUP, 0, lp_xy(w * 3 / 10, sy));
        assert!(capture_holder().is_invalid());

        // Column drag in pane 1, then one in pane 0.
        let ((x1, y1), (dx, dy)) = (size_divider_of(1), size_divider_of(0));
        let start = widths_of(0);
        send(p1, WM_LBUTTONDOWN, 1, lp_xy(x1, y1));
        assert_eq!(capture_holder(), p1);
        send(p0, WM_LBUTTONDOWN, 1, lp_xy(dx, dy));
        assert!(app(&|a| a.dragging_col.is_some_and(|(i, _, _)| i == 0)));
        assert_eq!(
            capture_holder(),
            p0,
            "pane 0's column drag lost its capture"
        );
        send(p0, WM_MOUSEMOVE, 1, lp_xy(dx - 40, dy));
        assert_ne!(widths_of(0), start, "pane 0's column drag did not resize");
        send(p0, WM_LBUTTONUP, 0, lp_xy(dx - 40, dy));
        assert!(capture_holder().is_invalid());

        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    thread_local! {
        /// `(target_hwnd, borrow_app)`: the window a capture thief delivers a button-up to when
        /// it loses capture (0: disarmed), and whether `APP` is borrowed during that delivery.
        static THIEF_TARGET: std::cell::Cell<(isize, bool)> =
            const { std::cell::Cell::new((0, false)) };
    }

    /// The previous capture owner's procedure: losing capture, it delivers a button-up to the
    /// gesture window (under an `APP` borrow when `borrow_app` is true, or normally with `APP`
    /// free), so the gesture ends inside `SetCapture`.
    unsafe extern "system" fn capture_thief_proc(
        hwnd: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
    ) -> LRESULT {
        if msg == WM_CAPTURECHANGED {
            let (target, borrow_app) = THIEF_TARGET.replace((0, false));
            if target != 0 {
                let target = HWND(target as *mut core::ffi::c_void);
                if borrow_app {
                    APP.with_borrow_mut(|_| send(target, WM_LBUTTONUP, 0, LPARAM(0)));
                } else {
                    send(target, WM_LBUTTONUP, 0, LPARAM(0));
                }
            }
        }
        // SAFETY: default handling for our own test window.
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    }

    /// Runs `start` (a button-down on `target`) while a separate top-level window holds capture
    /// and delivers a button-up to `target` (dropped under a borrow when `borrow_app`, or normal
    /// with `APP` free) as `target` takes capture from it.
    fn start_gesture_with_button_up_during_capture(
        target: HWND,
        borrow_app: bool,
        start: impl FnOnce(),
    ) {
        use windows::Win32::UI::Input::KeyboardAndMouse::SetCapture;
        use windows::Win32::UI::WindowsAndMessaging::WS_POPUP;
        let class = WideCString::new("STATIC").unwrap();
        let thief = OwnedWindow::create(&qx_win::user::WindowSpec {
            ex_style: Default::default(),
            class_name: &class,
            title: &class,
            style: WS_POPUP,
            x: 0,
            y: 0,
            width: 10,
            height: 10,
            parent: None,
            child_id: None,
            create_param: None,
        })
        .unwrap();
        // SAFETY: our own test window; the procedure outlives it.
        unsafe {
            let _ = qx_win::user::subclass_window(thief.hwnd(), capture_thief_proc, 0);
            SetCapture(thief.hwnd());
        }
        THIEF_TARGET.set((target.0 as isize, borrow_app));
        start();
        assert_eq!(
            THIEF_TARGET.get().0,
            0,
            "taking capture did not reach the old owner"
        );
        if capture_holder() == thief.hwnd() {
            release_capture();
        }
        drop(thief);
    }

    /// A column-divider drag cancelled while its pane takes capture (the old owner's
    /// `WM_CAPTURECHANGED` delivers a button-up under a borrow): the pane does not keep capture,
    /// and a later move and button-up change no width.
    #[test]
    fn column_drag_cancelled_while_taking_capture_keeps_no_capture() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let (_src, _dst, main_win, _, p0, _) = two_pane_gesture_window("qx-busy-colcap");
        let (x, y) = size_divider_of(0);
        let start = widths_of(0);
        start_gesture_with_button_up_during_capture(p0, true, || {
            send(p0, WM_LBUTTONDOWN, 1, lp_xy(x, y))
        });
        assert_ne!(
            capture_holder(),
            p0,
            "the pane kept capture for a cancelled drag"
        );
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().dragging_col.is_none()));
        send(p0, WM_MOUSEMOVE, 1, lp_xy(x - 60, y));
        send(p0, WM_LBUTTONUP, 0, lp_xy(x - 60, y));
        assert_eq!(
            widths_of(0),
            start,
            "input after the cancelled drag resized a column"
        );
        assert_ne!(capture_holder(), p0);
        assert_eq!(REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed), 1);
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// A column-divider drag ended by a normal button-up (with `APP` free) during `SetCapture`:
    /// `settle_gesture_capture` sees its gesture id is no longer live and releases capture, so
    /// neither immediately nor after a second button-up does the pane keep capture.
    #[test]
    fn column_drag_ended_while_taking_capture_keeps_no_capture() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let (_src, _dst, main_win, _, p0, _) = two_pane_gesture_window("qx-normal-colcap");
        let (x, y) = size_divider_of(0);
        let start = widths_of(0);
        start_gesture_with_button_up_during_capture(p0, false, || {
            send(p0, WM_LBUTTONDOWN, 1, lp_xy(x, y))
        });
        assert_ne!(
            capture_holder(),
            p0,
            "the pane kept capture for an ended drag"
        );
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().dragging_col.is_none()));
        send(p0, WM_MOUSEMOVE, 1, lp_xy(x - 60, y));
        send(p0, WM_LBUTTONUP, 0, lp_xy(x - 60, y));
        assert_eq!(
            widths_of(0),
            start,
            "input after the ended drag resized a column"
        );
        assert_ne!(capture_holder(), p0);
        assert_eq!(REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed), 0);
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// The same dropped-button-up case for a splitter drag on the main window.
    #[test]
    fn splitter_drag_cancelled_while_taking_capture_keeps_no_capture() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let (_src, _dst, main_win, main, _, _) = two_pane_gesture_window("qx-busy-splitcap");
        let (sx, sy, w) = vertical_splitter_point();
        let split = || APP.with_borrow(|s| s.as_ref().unwrap().layout.split_x);
        let start = split();
        start_gesture_with_button_up_during_capture(main, true, || {
            send(main, WM_LBUTTONDOWN, 1, lp_xy(sx, sy))
        });
        assert_ne!(
            capture_holder(),
            main,
            "the main window kept capture for a cancelled drag"
        );
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().dragging_splitter.is_none()));
        send(main, WM_MOUSEMOVE, 1, lp_xy(w * 3 / 10, sy));
        send(main, WM_LBUTTONUP, 0, lp_xy(w * 3 / 10, sy));
        assert_eq!(
            split(),
            start,
            "input after the cancelled drag moved the splitter"
        );
        assert_ne!(capture_holder(), main);
        assert_eq!(REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed), 1);
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// The same normal-button-up case (with `APP` free) for a splitter drag on the main window.
    #[test]
    fn splitter_drag_ended_while_taking_capture_keeps_no_capture() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let (_src, _dst, main_win, main, _, _) = two_pane_gesture_window("qx-normal-splitcap");
        let (sx, sy, w) = vertical_splitter_point();
        let split = || APP.with_borrow(|s| s.as_ref().unwrap().layout.split_x);
        let start = split();
        start_gesture_with_button_up_during_capture(main, false, || {
            send(main, WM_LBUTTONDOWN, 1, lp_xy(sx, sy))
        });
        assert_ne!(
            capture_holder(),
            main,
            "the main window kept capture for an ended drag"
        );
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().dragging_splitter.is_none()));
        send(main, WM_MOUSEMOVE, 1, lp_xy(w * 3 / 10, sy));
        send(main, WM_LBUTTONUP, 0, lp_xy(w * 3 / 10, sy));
        assert_eq!(
            split(),
            start,
            "input after the ended drag moved the splitter"
        );
        assert_ne!(capture_holder(), main);
        assert_eq!(REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed), 0);
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// The same normal-button-up case (with `APP` free) for an internal file drag on a pane.
    #[test]
    fn file_drag_ended_while_taking_capture_keeps_no_capture() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let (_src, _dst, main_win, _, p0, p1) = two_pane_gesture_window("qx-normal-filecap");
        let row0 = |i: usize| {
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                let pane = &app.panes[i];
                (0..pane.client_h)
                    .find(|&y| pane.hit_test(20, y, &app.theme) == PaneHit::Row(0))
                    .expect("row 0")
            })
        };
        let (y0, y1) = (row0(0), row0(1));
        let over_sub = screen_to_client(p0, client_to_screen(p1, POINT { x: 20, y: y1 }));
        DROPS_COMMITTED.set(0);
        start_gesture_with_button_up_during_capture(p0, false, || {
            send(p0, WM_LBUTTONDOWN, 1, lp_xy(20, y0))
        });
        assert_ne!(
            capture_holder(),
            p0,
            "the pane kept capture for an ended file drag"
        );
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().drag.is_none()));
        send(p0, WM_MOUSEMOVE, 1, lp_xy(over_sub.x, over_sub.y));
        send(p0, WM_LBUTTONUP, 0, lp_xy(over_sub.x, over_sub.y));
        assert_ne!(capture_holder(), p0);
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().drag.is_none()));
        assert_eq!(DROPS_COMMITTED.get(), 0);
        assert_eq!(REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed), 0);
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// Capture that moves, while `APP` is borrowed, from a dragging pane to a separate top-level
    /// window on the same thread stays with that window: the cancel clears the drag but never
    /// releases capture its gesture no longer holds.
    #[test]
    fn gesture_cancel_leaves_capture_held_by_another_top_level_window() {
        use windows::Win32::UI::Input::KeyboardAndMouse::SetCapture;
        use windows::Win32::UI::WindowsAndMessaging::WS_POPUP;
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let (_src, _dst, main_win, _, p0, _) = two_pane_gesture_window("qx-busy-capture");
        let y0 = APP.with_borrow(|s| {
            let app = s.as_ref().unwrap();
            (0..app.panes[0].client_h)
                .find(|&y| app.panes[0].hit_test(20, y, &app.theme) == PaneHit::Row(0))
                .expect("row 0")
        });
        let class = WideCString::new("STATIC").unwrap();
        let other_win = OwnedWindow::create(&qx_win::user::WindowSpec {
            ex_style: Default::default(),
            class_name: &class,
            title: &class,
            style: WS_POPUP,
            x: 0,
            y: 0,
            width: 10,
            height: 10,
            parent: None,
            child_id: None,
            create_param: None,
        })
        .unwrap();
        let other = other_win.hwnd();
        send(p0, WM_LBUTTONDOWN, 1, lp_xy(20, y0));
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().drag.is_some()));
        assert_eq!(capture_holder(), p0);

        // SAFETY: `other` is our own live window; the pane's `WM_CAPTURECHANGED` arrives under
        // the borrow.
        APP.with_borrow_mut(|_| unsafe { SetCapture(other) });
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().drag.is_none()));
        assert_eq!(
            capture_holder(),
            other,
            "the cancel released another window's capture"
        );
        send(p0, WM_LBUTTONUP, 0, lp_xy(20, y0));
        wait_until(Duration::from_millis(200), || false);
        assert_eq!(
            capture_holder(),
            other,
            "a later step released another window's capture"
        );
        assert_eq!(REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed), 1);

        release_capture();
        drop(other_win);
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// A UIA Invoke whose `WM_APP_UIA_INVOKE` is dropped under a borrow opens nothing and frees
    /// its reservation: a fresh Invoke on the same pane is accepted and opens its item.
    #[test]
    fn dropped_uia_invoke_frees_its_reservation() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let (_dir, main_win, pane) = uia_test_window("qx-busy-uia", &["x_dir"]);
        let pane_h = HWND(pane as *mut core::ffi::c_void);
        let generation = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].generation);
        let item = || qx_win::uia::UiaItem {
            generation,
            name: "x_dir".encode_utf16().collect(),
        };
        let src = &UIA_SOURCE;
        assert!(qx_win::uia::UiaListSource::invoke(src, pane, 0, item()));
        assert_eq!(
            dispatch_while_app_borrowed(
                pane_h,
                WM_APP_UIA_INVOKE,
                || {},
                Duration::from_millis(50)
            ),
            1
        );
        assert!(wait_until(Duration::from_secs(2), || {
            APP.with_borrow(|s| s.as_ref().unwrap().panes[0].uia_invoke.is_none())
        }));
        wait_until(Duration::from_millis(200), || false);
        assert!(
            !pane0_path().ends_with("x_dir"),
            "the dropped Invoke opened its item"
        );
        // The pump also delivers sent messages (UIA clients, COM), so count at least the Invoke.
        assert!(REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed) >= 1);

        assert!(
            qx_win::uia::UiaListSource::invoke(src, pane, 0, item()),
            "a fresh Invoke was refused: the dropped one kept its reservation"
        );
        assert!(
            wait_until(Duration::from_secs(5), || pane0_path().ends_with("x_dir")),
            "the fresh Invoke must open x_dir, got {}",
            pane0_path()
        );
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
    }

    /// A scroll dropped under a borrow (say the end of a thumb track) leaves no scrollbar
    /// out of step with the list: the drain puts the thumb back on the view.
    #[test]
    fn dropped_scroll_resyncs_the_scrollbar_to_the_view() {
        use windows::Win32::UI::WindowsAndMessaging::{GetScrollPos, SB_THUMBPOSITION, SB_VERT};
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = qx_win::LiveCounters::snapshot();
        let dir = TempDir::create("qx-busy-scroll", 300);
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::Single,
                paths: vec![WidePath::from_os_str(dir.0.as_os_str()).unwrap()],
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
        }));
        let (pane, sync) = APP.with_borrow(|s| {
            let app = s.as_ref().unwrap();
            (app.panes[0].hwnd(), app.panes[0].scroll_sync(&app.theme))
        });
        assert!(
            sync.max_range > sync.page as i32 * 2,
            "the list must scroll"
        );
        // Where a native thumb track leaves the thumb before the app's handler answers.
        qx_win::user::set_vscroll_info(pane, sync.max_range, sync.page, sync.max_range / 2);
        // SAFETY: our own pane.
        let pos = || unsafe { GetScrollPos(pane, SB_VERT) };
        assert_ne!(pos(), sync.pos);

        APP.with_borrow_mut(|_| send(pane, WM_VSCROLL, SB_THUMBPOSITION.0 as usize, LPARAM(0)));
        assert!(
            wait_until(Duration::from_secs(2), || pos() == sync.pos),
            "scrollbar left at {} while the view is at {}",
            pos(),
            sync.pos
        );
        assert_eq!(
            APP.with_borrow(|s| s.as_ref().unwrap().panes[0].scroll_y()),
            sync.pos,
            "the dropped scroll moved the view"
        );
        assert_eq!(REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed), 1);
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// A Delete keystroke that arrives while `APP` is borrowed is dropped, not replayed later
    /// (when it could hit another selection, or mean Shift+Delete): no delete command runs.
    #[test]
    fn delete_keystroke_while_app_borrowed_is_dropped() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::create("qx-busy-delete", 2);
        let before = qx_win::LiveCounters::snapshot();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::Single,
                paths: vec![WidePath::from_os_str(dir.0.as_os_str()).unwrap()],
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
        }));
        // Nothing selected, so the sanity run below deletes nothing.
        let pane = APP.with_borrow_mut(|s| {
            let app = s.as_mut().unwrap();
            let _ = app.panes[0].select_row(None, &app.theme);
            assert!(app.panes[0].selected_entry_names().is_empty());
            app.panes[0].hwnd()
        });
        let delete = |pane: HWND| {
            // SAFETY: our own pane; `WM_KEYDOWN` carries no pointers.
            unsafe { SendMessageW(pane, WM_KEYDOWN, Some(WPARAM(VK_DELETE.0 as usize)), None) };
        };
        DELETE_CALLS.set(0);

        APP.with_borrow_mut(|_| delete(pane));
        wait_until(Duration::from_millis(300), || false);
        assert_eq!(
            DELETE_CALLS.get(),
            0,
            "a keystroke under a borrow ran a delete later"
        );
        assert_eq!(REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed), 1);

        delete(pane);
        assert_eq!(
            DELETE_CALLS.get(),
            1,
            "the same keystroke normally reaches delete"
        );
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 2);
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// A folder-set menu command that arrives while `APP` is borrowed, before a late config load
    /// replaces the folder-set list, opens nothing (replayed, it would open whatever set now has
    /// that index).
    #[test]
    fn folder_set_command_while_app_borrowed_then_late_config_opens_nothing() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-busy-set-cfg", 0);
        let dir = TempDir::create("qx-busy-set", 1);
        let other = TempDir::create("qx-busy-set-other", 1);
        let path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();
        let paths = ConfigPaths::in_dir(&cfg_dir.0);
        Settings {
            folder_sets: vec![FolderSet {
                name: "Other".into(),
                layout: LayoutMode::Four,
                split_x: 0.5,
                split_y: 0.5,
                panes: vec![FolderSetPane {
                    tabs: vec![WidePath::from_os_str(other.0.as_os_str()).unwrap()],
                    active_tab: 0,
                }],
            }],
            ..Settings::default()
        }
        .save(&paths.settings_path)
        .unwrap();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_hook = Arc::clone(&gate);
        let config_hooks = qx_core::config_worker::ConfigTestHooks {
            read_hook: Some(Arc::new(move |_| {
                let (lock, cvar) = &*gate_hook;
                let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*open {
                    open = cvar.wait(open).unwrap_or_else(|e| e.into_inner());
                }
                Ok(())
            })),
            ..Default::default()
        };
        let before = qx_win::LiveCounters::snapshot();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::Single,
                paths: vec![path.clone()],
                cli_override: true,
                config_paths: Some(paths),
                config_hooks,
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();
        let hwnd = main_win.hwnd();
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().config_pending));
        FOLDER_SET_LOADS.set(0);

        APP.with_borrow_mut(|_| {
            // SAFETY: our own window; a menu `WM_COMMAND` carries no pointers.
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_COMMAND,
                    Some(WPARAM(CMD_FOLDER_SET_LOAD_BASE)),
                    None,
                )
            };
        });
        {
            let (lock, cvar) = &*gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref()
                    .is_some_and(|a| !a.config_pending && a.settings.folder_sets.len() == 1)
            })
        }));
        wait_until(Duration::from_millis(300), || false);
        assert_eq!(
            FOLDER_SET_LOADS.get(),
            0,
            "a command under a borrow opened a folder set"
        );
        APP.with_borrow(|s| {
            let app = s.as_ref().unwrap();
            assert_eq!(app.layout.mode, LayoutMode::Single);
            assert_eq!(app.panes[0].path(), &path);
        });
        assert_eq!(REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed), 1);
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// `WM_DESTROY` under a borrow while a drain is already posted (to a window that is then
    /// gone): teardown still completes exactly once when the borrow ends, saving the session and
    /// posting exactly one `WM_QUIT`. Debug builds assert this never happens; the test allows it.
    #[test]
    fn destroy_while_app_borrowed_with_drain_posted_tears_down_once() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-busy-destroy-cfg", 0);
        let dir = TempDir::create("qx-busy-destroy", 1);
        let paths = ConfigPaths::in_dir(&cfg_dir.0);
        let before = qx_win::LiveCounters::snapshot();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::Single,
                paths: vec![WidePath::from_os_str(dir.0.as_os_str()).unwrap()],
                cli_override: false,
                config_paths: Some(paths.clone()),
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref()
                    .is_some_and(|a| !a.config_pending && !a.panes[0].loading)
            })
        }));
        switch_layout(LayoutMode::TwoSideBySide);
        pump_pending_messages();
        let hwnd = main_win.hwnd();
        MAIN_DESTROYS.set(0);

        APP.with_borrow_mut(|_| {
            // SAFETY: our own window; the wake carries no pointers.
            unsafe { SendMessageW(hwnd, WM_APP_FILEOP, None, None) };
        });
        assert!(DEFERRED.with(|d| d.drain_posted.get()), "a drain is posted");
        ALLOW_BUSY_DESTROY.set(true);
        APP.with_borrow_mut(move |_| drop(main_win));
        ALLOW_BUSY_DESTROY.set(false);
        assert!(!is_window(hwnd));
        assert_eq!(
            MAIN_DESTROYS.get(),
            1,
            "teardown must complete when the borrow ends"
        );
        assert!(APP.with_borrow(Option::is_none));

        assert_eq!(count_quits_while_pumping(Duration::from_millis(300)), 1);
        assert_eq!(MAIN_DESTROYS.get(), 1, "teardown must run exactly once");
        let saved = SessionState::load(&paths.session_path);
        assert!(saved.existed, "the session was not saved");
        assert_eq!(saved.value.layout, LayoutMode::TwoSideBySide);
        REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// A drain that shows a modal file-conflict prompt keeps the only drain slot while the
    /// prompt's loop pumps: work deferred meanwhile waits for a second drain after it.
    #[test]
    fn modal_prompt_inside_a_drain_does_not_start_a_second_drain() {
        thread_local! {
            static MAIN: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
        }
        fn skip_after_pumping(prompt: &FileOpPrompt) -> PromptReply {
            assert!(matches!(prompt, FileOpPrompt::Conflict { .. }));
            let main = HWND(MAIN.get() as *mut core::ffi::c_void);
            // Like the dialog's modal loop: new work is deferred, and messages are pumped.
            APP.with_borrow_mut(|_| {
                // SAFETY: our own window; the wake carries no pointers.
                unsafe { SendMessageW(main, WM_APP_CONFIG, None, None) };
            });
            wait_until(Duration::from_millis(200), || false);
            assert_eq!(
                DRAINS.get().2,
                1,
                "a second drain started inside the modal prompt"
            );
            PromptReply::Conflict(qx_core::file_ops::ConflictDecision {
                choice: qx_core::file_ops::ConflictChoice::Skip,
                apply_to_all: false,
            })
        }

        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _com = ComInit::sta().unwrap();
        let root = TempDir::create("qx-drain-modal", 0);
        let (src, dst) = (root.0.join("src"), root.0.join("dst"));
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&dst).unwrap();
        std::fs::write(src.join("a.txt"), b"new").unwrap();
        std::fs::write(dst.join("a.txt"), b"old").unwrap();
        let wp_src = WidePath::from_os_str(src.as_os_str()).unwrap();
        let wp_dst = WidePath::from_os_str(dst.as_os_str()).unwrap();
        let before = qx_win::LiveCounters::snapshot();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::TwoSideBySide,
                paths: vec![wp_src.clone(), wp_dst.clone()],
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref()
                    .is_some_and(|a| a.panes.iter().all(|p| !p.loading))
            })
        }));
        MAIN.set(main_win.hwnd().0 as isize);
        DRAINS.set((0, 0, 0));
        ANSWER_PROMPT.set(Some(skip_after_pumping));

        submit_file_op(FileOpRequest::Copy {
            items: vec![(wp_src, "a.txt".encode_utf16().collect())],
            dst_dir: wp_dst,
        });
        let wakes = dispatch_while_app_borrowed(
            main_win.hwnd(),
            WM_APP_FILEOP,
            || {},
            Duration::from_millis(500),
        );
        assert!(wakes > 0);
        assert!(wait_until(Duration::from_secs(10), || {
            APP.with_borrow(|s| s.as_ref().is_some_and(|a| a.file_op_completions >= 1))
                && DRAINS.get().0 >= 2
                && DRAINS.get().1 == 0
        }));
        let (_, depth, max) = DRAINS.get();
        assert_eq!((depth, max), (0, 1), "drains must never nest");
        assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"old");
        ANSWER_PROMPT.set(None);
        REENTRANT_APP_MESSAGES.swap(0, Ordering::Relaxed);
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// A pane with nothing to draw icons for (empty folder) ends its paint with `APP` released.
    #[test]
    fn pane_paint_without_icons_ends_paint_with_app_released() {
        thread_local! {
            static ENDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        }
        fn check() {
            assert!(!app_is_borrowed(), "EndPaint ran while APP was borrowed");
            ENDS.set(ENDS.get() + 1);
        }
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::create("qx-noicon-paint", 0);
        let before = qx_win::LiveCounters::snapshot();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::Single,
                paths: vec![WidePath::from_os_str(dir.0.as_os_str()).unwrap()],
                ..StartupConfig::default()
            },
            true,
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
        }));
        let pane = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].hwnd());
        ENDS.set(0);
        BEFORE_END_PAINT.set(Some(check));
        invalidate_rect(pane, None);
        qx_win::user::update_window(pane);
        BEFORE_END_PAINT.set(None);
        assert!(ENDS.get() > 0, "the pane never painted");
        shutdown_main_window(main_win);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    /// A corrupt or newer-version file makes the startup load land late, after the window is up;
    /// applying it swaps the menu bar (`SetMenu` sends messages to our windows). Nothing may
    /// re-enter a window procedure while `APP` is borrowed (`shutdown_main_window` checks).
    #[test]
    fn late_apply_of_corrupt_or_newer_config_never_reenters_borrowed_app() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::create("qx-late-bad-dir", 3);
        let path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();
        let before = qx_win::LiveCounters::snapshot();
        for (file, bytes) in [
            ("settings.toml", "this is [[ not toml"),
            (
                "settings.toml",
                "version = 99
",
            ),
            ("session.toml", "this is [[ not toml"),
            (
                "session.toml",
                "version = 99
",
            ),
        ] {
            let cfg_dir = TempDir::create("qx-late-bad-cfg", 0);
            std::fs::write(cfg_dir.0.join(file), bytes).unwrap();
            let gate = Arc::new((Mutex::new(false), Condvar::new()));
            let gate_hook = Arc::clone(&gate);
            let config_hooks = qx_core::config_worker::ConfigTestHooks {
                read_hook: Some(Arc::new(move |_| {
                    let (lock, cvar) = &*gate_hook;
                    let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !*open {
                        open = cvar.wait(open).unwrap_or_else(|e| e.into_inner());
                    }
                    Ok(())
                })),
                ..Default::default()
            };
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Four,
                    paths: vec![path.clone()],
                    cli_override: false,
                    config_paths: Some(ConfigPaths::in_dir(&cfg_dir.0)),
                    config_hooks,
                    ..StartupConfig::default()
                },
                true,
            )
            .unwrap();
            assert!(APP.with_borrow(|s| s.as_ref().unwrap().config_pending));
            pump_pending_messages();
            {
                let (lock, cvar) = &*gate;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
            assert!(
                wait_until(Duration::from_secs(5), || {
                    APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.config_pending))
                }),
                "{file} {bytes:?}: late config never applied"
            );
            wait_until(Duration::from_millis(200), || false);
            let kept_aside = std::fs::read_dir(&cfg_dir.0)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name() != file)
                .any(|e| std::fs::read(e.path()).is_ok_and(|b| b == bytes.as_bytes()));
            assert!(
                kept_aside,
                "{file} {bytes:?}: original bytes were not kept aside"
            );
            shutdown_main_window(main_win);
        }
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn user_actions_before_late_config_load_beat_session_restore() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir_start = TempDir::create("qx-uact-start", 1);
        let dir_user = TempDir::create("qx-uact-user", 2);
        let dir_sess = TempDir::create("qx-uact-sess", 3);
        let path_start = WidePath::from_os_str(dir_start.0.as_os_str()).unwrap();
        let path_user = WidePath::from_os_str(dir_user.0.as_os_str()).unwrap();
        let path_sess = WidePath::from_os_str(dir_sess.0.as_os_str()).unwrap();
        let before = qx_win::LiveCounters::snapshot();

        let run_case = |tag: &str, act: &dyn Fn(HWND), verify: &dyn Fn(&App)| {
            let cfg_dir = TempDir::create(tag, 0);
            let paths = ConfigPaths::in_dir(&cfg_dir.0);
            Settings {
                lang: qx_core::Lang::Ko,
                restore_session: true,
                ..Settings::default()
            }
            .save(&paths.settings_path)
            .unwrap();
            SessionState {
                layout: LayoutMode::Single,
                split_x: 0.25,
                split_y: 0.25,
                active_pane: 0,
                window: None,
                panes: vec![SessionPane {
                    tabs: vec![SessionTab {
                        path: path_sess.clone(),
                        sort: qx_core::SortSpec {
                            column: SortColumn::Size,
                            descending: true,
                        },
                    }],
                    active_tab: 0,
                    columns: ColumnWidths {
                        size: 200,
                        modified: 200,
                        kind: 200,
                    },
                }],
            }
            .save(&paths.session_path)
            .unwrap();

            let gate = Arc::new((Mutex::new(false), Condvar::new()));
            let gate_hook = Arc::clone(&gate);
            let config_hooks = qx_core::config_worker::ConfigTestHooks {
                read_hook: Some(Arc::new(move |_| {
                    let (lock, cvar) = &*gate_hook;
                    let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !*open {
                        open = cvar.wait(open).unwrap_or_else(|e| e.into_inner());
                    }
                    Ok(())
                })),
                ..Default::default()
            };

            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Four,
                    paths: vec![path_start.clone()],
                    cli_override: false,
                    config_paths: Some(paths),
                    config_hooks,
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            let main_hwnd = main_win.hwnd();
            assert!(APP.with_borrow(|s| s.as_ref().unwrap().config_pending));

            // Perform the user action while config is still blocked.
            act(main_hwnd);

            // Release the config read and wait for settings to apply.
            {
                let (lock, cvar) = &*gate;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.config_pending && a.panes.iter().all(|p| !p.loading))
                })
            }));

            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert_eq!(
                    app.settings.lang,
                    qx_core::Lang::Ko,
                    "settings must still apply after user action"
                );
                verify(app);
            });

            shutdown_main_window(main_win);
        };

        // 1. Submitting a path from the address edit (WM_KEYDOWN VK_RETURN).
        let path_user_str = dir_user.0.to_string_lossy().into_owned();
        let path_user_c = path_user.clone();
        run_case(
            "qx-uact-addr",
            &move |_| {
                let edit_h = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].edit_hwnd());
                let wide: Vec<u16> = path_user_str.encode_utf16().chain([0]).collect();
                // SAFETY: `edit_h` is our owned child EDIT window and `wide` is NUL-terminated.
                unsafe {
                    let _ = SendMessageW(
                        edit_h,
                        windows::Win32::UI::WindowsAndMessaging::WM_SETTEXT,
                        Some(WPARAM(0)),
                        Some(LPARAM(wide.as_ptr() as isize)),
                    );
                    let _ = SendMessageW(
                        edit_h,
                        WM_KEYDOWN,
                        Some(WPARAM(VK_RETURN.0 as usize)),
                        Some(LPARAM(0)),
                    );
                }
            },
            &move |app| {
                assert_eq!(app.layout.mode, LayoutMode::Four);
                assert_eq!(app.panes[0].path(), &path_user_c);
            },
        );

        // 2. Dragging the main splitter (WM_LBUTTONDOWN + WM_MOUSEMOVE + WM_LBUTTONUP).
        run_case(
            "qx-uact-split",
            &|main_hwnd| {
                let (sx, sy, target_x) = APP.with_borrow(|s| {
                    let app = s.as_ref().unwrap();
                    let geom = app.layout.compute(
                        app.client_w,
                        app.pane_area_height(),
                        app.theme.splitter_px,
                    );
                    let vs = geom
                        .splitters
                        .iter()
                        .find(|sp| sp.axis == SplitterAxis::Vertical)
                        .unwrap();
                    let mid_x = (vs.rect.left + vs.rect.right) / 2;
                    let top_y = vs.rect.top + 10;
                    (mid_x, top_y, (app.client_w as f32 * 0.7) as i32)
                });
                let lp_down = LPARAM(((sy as isize) << 16) | (sx as isize & 0xFFFF));
                let lp_move = LPARAM(((sy as isize) << 16) | (target_x as isize & 0xFFFF));
                // SAFETY: `main_hwnd` is our owned main window.
                unsafe {
                    let _ = SendMessageW(main_hwnd, WM_LBUTTONDOWN, Some(WPARAM(1)), Some(lp_down));
                    let _ = SendMessageW(main_hwnd, WM_MOUSEMOVE, Some(WPARAM(1)), Some(lp_move));
                    let _ = SendMessageW(main_hwnd, WM_LBUTTONUP, Some(WPARAM(0)), Some(lp_move));
                }
            },
            &|app| {
                assert_eq!(app.layout.mode, LayoutMode::Four);
                assert!(
                    app.layout.split_x > 0.6,
                    "user splitter drag must survive late config load (got {})",
                    app.layout.split_x
                );
            },
        );

        // 3. Opening a tab, sorting, and switching layout directly.
        let path_user_c2 = path_user.clone();
        run_case(
            "qx-uact-tabs",
            &move |_| {
                switch_layout(LayoutMode::TwoSideBySide);
                open_tab_in_pane(0, Some(path_user_c2.clone()));
                sort_pane(0, SortColumn::Modified);
            },
            &move |app| {
                assert_eq!(app.layout.mode, LayoutMode::TwoSideBySide);
                assert_eq!(app.panes[0].tabs.len(), 2);
                assert_eq!(app.panes[0].path(), &path_user);
                assert_eq!(app.panes[0].sort_spec().column, SortColumn::Modified);
            },
        );

        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn shutdown_with_stalled_log_sink_does_not_hang_ui_thread() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-stalled-log-cfg", 0);
        let dir_a = TempDir::create("qx-stalled-log-a", 1);
        let path_a = WidePath::from_os_str(dir_a.0.as_os_str()).unwrap();
        let paths = ConfigPaths::in_dir(&cfg_dir.0);

        let _ = qx_core::logging::init_with_dir(&paths.log_dir, log::LevelFilter::Warn);

        // Stall the global FileLogger's synchronous write_lock on a helper thread.
        let log_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let log_release = Arc::new((Mutex::new(false), Condvar::new()));
        let le_c = Arc::clone(&log_entered);
        let lr_c = Arc::clone(&log_release);
        qx_core::logging::set_global_write_hook(Some(Arc::new(move || {
            {
                let (lock, cvar) = &*le_c;
                *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                cvar.notify_all();
            }
            let (lock, cvar) = &*lr_c;
            let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*open {
                open = cvar.wait(open).unwrap_or_else(|e| e.into_inner());
            }
        })));
        let stall_log_thread = std::thread::spawn(|| {
            log::warn!("occupy global logger write_lock");
        });
        {
            let (lock, cvar) = &*log_entered;
            let mut entered = lock.lock().unwrap();
            while !*entered {
                entered = cvar.wait(entered).unwrap();
            }
        }

        // Also stall config startup read so WM_DESTROY + ConfigWorker emit shutdown warnings.
        let cfg_gate = Arc::new((Mutex::new(false), Condvar::new()));
        let cfg_gate_c = Arc::clone(&cfg_gate);
        let config_hooks = qx_core::config_worker::ConfigTestHooks {
            read_hook: Some(Arc::new(move |_| {
                let (lock, cvar) = &*cfg_gate_c;
                let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*open {
                    open = cvar.wait(open).unwrap_or_else(|e| e.into_inner());
                }
                Ok(())
            })),
            ..Default::default()
        };

        let before = qx_win::LiveCounters::snapshot();
        let main_win = create_main_window(
            StartupConfig {
                layout: LayoutMode::Single,
                paths: vec![path_a],
                cli_override: true,
                config_paths: Some(paths),
                config_shutdown_timeout: Duration::from_millis(120),
                config_hooks,
                ..StartupConfig::default()
            },
            false,
        )
        .unwrap();

        let t0 = Instant::now();
        shutdown_main_window(main_win);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "shutdown hung on stalled log sink: {elapsed:?}"
        );

        // Cleanly release both the log sink and the detached config worker.
        qx_core::logging::set_global_write_hook(None);
        {
            let (lock, cvar) = &*log_release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        stall_log_thread.join().unwrap();
        {
            let (lock, cvar) = &*cfg_gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && qx_win::LiveCounters::snapshot() != before {
            std::thread::sleep(Duration::from_millis(10));
        }
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn config_worker_spawn_failure_keeps_defaults_allows_retry_and_saves_on_exit() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir_a = TempDir::create("qx-spawn-fail-a", 1);
        let dir_b = TempDir::create("qx-spawn-fail-b", 2);
        let dir_c = TempDir::create("qx-spawn-fail-c", 3);
        let path_a = WidePath::from_os_str(dir_a.0.as_os_str()).unwrap();
        let path_b = WidePath::from_os_str(dir_b.0.as_os_str()).unwrap();
        let path_c = WidePath::from_os_str(dir_c.0.as_os_str()).unwrap();

        let make_nonempty_session = || SessionState {
            layout: LayoutMode::TwoSideBySide,
            split_x: 0.42,
            split_y: 0.5,
            active_pane: 1,
            window: None,
            panes: vec![
                qx_core::config::SessionPane {
                    tabs: vec![qx_core::config::SessionTab {
                        path: path_b.clone(),
                        sort: qx_core::SortSpec::default(),
                    }],
                    active_tab: 0,
                    columns: qx_core::config::ColumnWidths::default(),
                },
                qx_core::config::SessionPane {
                    tabs: vec![qx_core::config::SessionTab {
                        path: path_c.clone(),
                        sort: qx_core::SortSpec::default(),
                    }],
                    active_tab: 0,
                    columns: qx_core::config::ColumnWidths::default(),
                },
            ],
        };

        let before = qx_win::LiveCounters::snapshot();

        // Sub-case A: pre-existing settings with multiple folder sets + non-default preferences
        // AND pre-existing nonempty session. Startup spawn fails -> failed retry preserves disk ->
        // recovered retry reloads the real file, merges the new folder set on top of it, and
        // closing without session changes leaves session.toml byte-identical.
        {
            let cfg_dir = TempDir::create("qx-spawn-fail-cfg-a", 0);
            let paths = ConfigPaths::in_dir(&cfg_dir.0);

            let mut existing_settings = Settings {
                lang: qx_core::Lang::Ko,
                log_level: log::LevelFilter::Debug,
                max_cached_hidden_tabs: 48,
                restore_session: true,
                ..Settings::default()
            };
            assert!(existing_settings.upsert_folder_set(FolderSet {
                name: "Work".to_string(),
                layout: LayoutMode::TwoSideBySide,
                split_x: 0.5,
                split_y: 0.5,
                panes: vec![
                    FolderSetPane {
                        tabs: vec![path_a.clone()],
                        active_tab: 0,
                    },
                    FolderSetPane {
                        tabs: vec![path_b.clone()],
                        active_tab: 0,
                    },
                ],
            }));
            assert!(existing_settings.upsert_folder_set(FolderSet {
                name: "Personal".to_string(),
                layout: LayoutMode::Single,
                split_x: 0.5,
                split_y: 0.5,
                panes: vec![FolderSetPane {
                    tabs: vec![path_c.clone()],
                    active_tab: 0,
                }],
            }));
            existing_settings.save(&paths.settings_path).unwrap();
            let orig_settings_bytes = std::fs::read(&paths.settings_path).unwrap();

            let existing_session = make_nonempty_session();
            existing_session.save(&paths.session_path).unwrap();
            let orig_session_bytes = std::fs::read(&paths.session_path).unwrap();

            let fail_spawn = Arc::new(AtomicBool::new(true));
            let fail_c = Arc::clone(&fail_spawn);
            let config_hooks = qx_core::config_worker::ConfigTestHooks {
                fail_spawn: Some(Arc::new(move || fail_c.load(Ordering::Acquire))),
                ..Default::default()
            };

            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_a.clone()],
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    config_hooks,
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            let main_hwnd = main_win.hwnd();

            // Startup worker spawn failed: UI must clear config_pending, record unloaded state,
            // stay on defaults, and leave both files untouched on disk.
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(!app.config_pending);
                assert!(!app.settings_loaded);
                assert!(!app.settings_save_in_flight);
                assert_eq!(app.settings, Settings::default());
            });
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
            }));
            assert_eq!(
                std::fs::read(&paths.settings_path).unwrap(),
                orig_settings_bytes
            );
            assert_eq!(
                std::fs::read(&paths.session_path).unwrap(),
                orig_session_bytes
            );

            // Folder-set save while spawn still fails: refused, tells user, leaves disk untouched.
            assert!(!save_current_folder_set("RetrySet"));
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(!app.settings_save_in_flight);
                assert!(!app.settings_loaded);
                assert!(app.settings.folder_sets.is_empty());
                assert!(app.file_op_banner.is_visible());
            });
            assert_eq!(
                qx_win::user::menu_item_text_by_command(main_hwnd, CMD_FOLDER_SET_LOAD_BASE as u32),
                None
            );
            assert_eq!(
                std::fs::read(&paths.settings_path).unwrap(),
                orig_settings_bytes
            );

            // Allow worker thread creation again: retry MUST read the real settings.toml first
            // and merge "RetrySet" on top of it, preserving "Work", "Personal", and preferences!
            fail_spawn.store(false, Ordering::Release);
            assert!(save_current_folder_set("RetrySet"));
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        !a.settings_save_in_flight
                            && a.settings_loaded
                            && a.settings.folder_sets.len() == 3
                    })
                })
            }));
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert_eq!(app.settings.lang, qx_core::Lang::Ko);
                assert_eq!(app.settings.log_level, log::LevelFilter::Debug);
                assert_eq!(app.settings.max_cached_hidden_tabs, 48);
                assert!(app.settings.restore_session);
                let names: Vec<&str> = app
                    .settings
                    .folder_sets
                    .iter()
                    .map(|f| f.name.as_str())
                    .collect();
                assert_eq!(names, vec!["Work", "Personal", "RetrySet"]);
            });
            assert_eq!(
                qx_win::user::menu_item_text_by_command(main_hwnd, CMD_FOLDER_SET_LOAD_BASE as u32)
                    .as_deref(),
                Some("Work")
            );
            assert_eq!(
                qx_win::user::menu_item_text_by_command(
                    main_hwnd,
                    (CMD_FOLDER_SET_LOAD_BASE + 1) as u32
                )
                .as_deref(),
                Some("Personal")
            );
            assert_eq!(
                qx_win::user::menu_item_text_by_command(
                    main_hwnd,
                    (CMD_FOLDER_SET_LOAD_BASE + 2) as u32
                )
                .as_deref(),
                Some("RetrySet")
            );

            // Verify exact settings.toml contents on disk after merge.
            let disk_settings = Settings::load(&paths.settings_path);
            assert!(!disk_settings.write_protected);
            assert_eq!(disk_settings.value.lang, qx_core::Lang::Ko);
            assert_eq!(disk_settings.value.log_level, log::LevelFilter::Debug);
            assert_eq!(disk_settings.value.max_cached_hidden_tabs, 48);
            let disk_names: Vec<&str> = disk_settings
                .value
                .folder_sets
                .iter()
                .map(|f| f.name.as_str())
                .collect();
            assert_eq!(disk_names, vec!["Work", "Personal", "RetrySet"]);

            // Close WITHOUT any session/navigation changes: unloaded session.toml MUST stay
            // byte-identical!
            shutdown_main_window(main_win);
            assert_eq!(
                std::fs::read(&paths.session_path).unwrap(),
                orig_session_bytes,
                "unloaded session.toml must remain untouched on close when user made no changes"
            );
        }

        // Sub-case B: newer-schema settings.toml (version = 99) + nonempty session.toml.
        // Startup spawn fails -> worker recovers -> folder-set save refuses to replace the
        // newer-schema file and marks settings write-protected; close leaves both files exact.
        {
            let cfg_dir = TempDir::create("qx-spawn-fail-cfg-b", 0);
            let paths = ConfigPaths::in_dir(&cfg_dir.0);
            let newer_bytes = b"version = 99\nlang = \"ko\"\nfuture_field = \"preserve-me\"\n";
            std::fs::write(&paths.settings_path, newer_bytes).unwrap();
            let existing_session = make_nonempty_session();
            existing_session.save(&paths.session_path).unwrap();
            let orig_session_bytes = std::fs::read(&paths.session_path).unwrap();

            let fail_spawn = Arc::new(AtomicBool::new(true));
            let fail_c = Arc::clone(&fail_spawn);
            let config_hooks = qx_core::config_worker::ConfigTestHooks {
                fail_spawn: Some(Arc::new(move || fail_c.load(Ordering::Acquire))),
                ..Default::default()
            };

            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_a.clone()],
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    config_hooks,
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
            }));

            fail_spawn.store(false, Ordering::Release);
            assert!(save_current_folder_set("ShouldBeRefused"));
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.settings_save_in_flight))
            }));
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(app.settings_write_protected);
                assert!(app.settings.folder_sets.is_empty());
                assert!(app.file_op_banner.is_visible());
            });

            shutdown_main_window(main_win);
            assert_eq!(
                std::fs::read(&paths.settings_path).unwrap(),
                newer_bytes,
                "newer-schema settings.toml must never be replaced or moved after spawn-failure retry"
            );
            assert!(
                !paths.settings_path.with_extension("toml.v99.bak").exists(),
                "newer-schema settings.toml must not be backed up/moved"
            );
            assert_eq!(
                std::fs::read(&paths.session_path).unwrap(),
                orig_session_bytes,
                "unloaded session.toml must remain untouched on close without changes"
            );
        }

        // Sub-case C: startup spawn fails -> worker recovers -> user explicitly navigates pane 0
        // (`user_interacted = true`) -> exit DOES persist the user's new session.
        {
            let cfg_dir = TempDir::create("qx-spawn-fail-cfg-c", 0);
            let paths = ConfigPaths::in_dir(&cfg_dir.0);
            let existing_session = make_nonempty_session();
            existing_session.save(&paths.session_path).unwrap();

            let fail_spawn = Arc::new(AtomicBool::new(true));
            let fail_c = Arc::clone(&fail_spawn);
            let config_hooks = qx_core::config_worker::ConfigTestHooks {
                fail_spawn: Some(Arc::new(move || fail_c.load(Ordering::Acquire))),
                ..Default::default()
            };

            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_a.clone()],
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    config_hooks,
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
            }));

            fail_spawn.store(false, Ordering::Release);
            navigate_pane(0, path_b.clone(), true);
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
            }));
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(app.user_interacted);
                assert!(app.session_snapshot_changed());
            });

            shutdown_main_window(main_win);
            let saved = SessionState::load(&paths.session_path);
            assert!(saved.existed);
            assert_eq!(saved.value.layout, LayoutMode::Single);
            assert_eq!(saved.value.panes.len(), 1);
            assert_eq!(saved.value.panes[0].tabs[0].path, path_b);
        }

        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn unloaded_session_survives_alt_f4_modifier_and_disabled_restore_close() {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            VK_CONTROL, VK_F4, VK_MENU, VK_RETURN, VK_SHIFT,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            SendMessageW, WM_KEYDOWN, WM_MOUSEMOVE, WM_SETFOCUS, WM_SYSKEYDOWN,
        };

        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir_a = TempDir::create("qx-unloaded-a", 1);
        let dir_b = TempDir::create("qx-unloaded-b", 2);
        let dir_c = TempDir::create("qx-unloaded-c", 3);
        let path_a = WidePath::from_os_str(dir_a.0.as_os_str()).unwrap();
        let path_b = WidePath::from_os_str(dir_b.0.as_os_str()).unwrap();
        let path_c = WidePath::from_os_str(dir_c.0.as_os_str()).unwrap();

        let make_nonempty_session = || SessionState {
            layout: LayoutMode::TwoSideBySide,
            split_x: 0.42,
            split_y: 0.5,
            active_pane: 1,
            window: None,
            panes: vec![
                qx_core::config::SessionPane {
                    tabs: vec![qx_core::config::SessionTab {
                        path: path_b.clone(),
                        sort: qx_core::SortSpec::default(),
                    }],
                    active_tab: 0,
                    columns: qx_core::config::ColumnWidths::default(),
                },
                qx_core::config::SessionPane {
                    tabs: vec![qx_core::config::SessionTab {
                        path: path_c.clone(),
                        sort: qx_core::SortSpec::default(),
                    }],
                    active_tab: 0,
                    columns: qx_core::config::ColumnWidths::default(),
                },
            ],
        };

        let before = qx_win::LiveCounters::snapshot();

        // Case 1: startup spawn failure -> recover worker -> close via Alt+F4 key path on pane 0.
        // Snapshot matches baseline so session.toml stays byte-identical.
        {
            let cfg_dir = TempDir::create("qx-unloaded-altf4", 0);
            let paths = ConfigPaths::in_dir(&cfg_dir.0);
            make_nonempty_session().save(&paths.session_path).unwrap();
            let orig_session_bytes = std::fs::read(&paths.session_path).unwrap();

            let fail_spawn = Arc::new(AtomicBool::new(true));
            let fail_c = Arc::clone(&fail_spawn);
            let config_hooks = qx_core::config_worker::ConfigTestHooks {
                fail_spawn: Some(Arc::new(move || fail_c.load(Ordering::Acquire))),
                ..Default::default()
            };

            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_a.clone()],
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    config_hooks,
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
            }));
            fail_spawn.store(false, Ordering::Release);

            let pane0_hwnd = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].hwnd());
            let alt_lparam = LPARAM(1isize << 29);
            // SAFETY: `pane0_hwnd` is our owned child window.
            unsafe {
                let _ = SendMessageW(
                    pane0_hwnd,
                    WM_SYSKEYDOWN,
                    Some(WPARAM(usize::from(VK_F4.0))),
                    Some(alt_lparam),
                );
            }
            APP.with_borrow(|s| {
                if let Some(app) = s.as_ref() {
                    assert!(app.user_interacted);
                    assert!(
                        !app.session_snapshot_changed(),
                        "Alt+F4 must not alter the persisted session snapshot"
                    );
                }
            });
            shutdown_main_window(main_win);
            assert_eq!(
                std::fs::read(&paths.session_path).unwrap(),
                orig_session_bytes,
                "closing via Alt+F4 after spawn failure must preserve session.toml byte-for-byte"
            );
        }

        // Case 2: startup spawn failure -> recover worker -> modifier key presses, focus, and
        // mouse move followed by close MUST leave session.toml byte-identical.
        {
            let cfg_dir = TempDir::create("qx-unloaded-mod", 0);
            let paths = ConfigPaths::in_dir(&cfg_dir.0);
            make_nonempty_session().save(&paths.session_path).unwrap();
            let orig_session_bytes = std::fs::read(&paths.session_path).unwrap();

            let fail_spawn = Arc::new(AtomicBool::new(true));
            let fail_c = Arc::clone(&fail_spawn);
            let config_hooks = qx_core::config_worker::ConfigTestHooks {
                fail_spawn: Some(Arc::new(move || fail_c.load(Ordering::Acquire))),
                ..Default::default()
            };

            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_a.clone()],
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    config_hooks,
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
            }));
            fail_spawn.store(false, Ordering::Release);

            let pane0_hwnd = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].hwnd());
            // SAFETY: `pane0_hwnd` is our owned child window.
            unsafe {
                let _ = SendMessageW(
                    pane0_hwnd,
                    WM_SYSKEYDOWN,
                    Some(WPARAM(usize::from(VK_MENU.0))),
                    Some(LPARAM(0)),
                );
                let _ = SendMessageW(
                    pane0_hwnd,
                    WM_KEYDOWN,
                    Some(WPARAM(usize::from(VK_SHIFT.0))),
                    Some(LPARAM(0)),
                );
                let _ = SendMessageW(
                    pane0_hwnd,
                    WM_KEYDOWN,
                    Some(WPARAM(usize::from(VK_CONTROL.0))),
                    Some(LPARAM(0)),
                );
                let _ = SendMessageW(pane0_hwnd, WM_SETFOCUS, Some(WPARAM(0)), Some(LPARAM(0)));
                let _ = SendMessageW(
                    pane0_hwnd,
                    WM_MOUSEMOVE,
                    Some(WPARAM(0)),
                    Some(LPARAM((16 << 16) | 16)),
                );
            }
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(app.user_interacted);
                assert!(
                    !app.session_snapshot_changed(),
                    "modifiers, focus, and mouse moves must not alter the persisted snapshot"
                );
            });
            shutdown_main_window(main_win);
            assert_eq!(
                std::fs::read(&paths.session_path).unwrap(),
                orig_session_bytes,
                "modifier/focus/mousemove + close after spawn failure must preserve session.toml"
            );
        }

        // Case 3: `restore_session = false` in settings.toml + valid saved session:
        // (a) close with no changes -> bytes unchanged;
        // (b) Enter on the unchanged address bar, then close -> bytes unchanged;
        // (c) navigate to a different folder, then close -> saved.
        {
            let cfg_dir = TempDir::create("qx-unloaded-norestore", 0);
            let paths = ConfigPaths::in_dir(&cfg_dir.0);
            Settings {
                restore_session: false,
                ..Settings::default()
            }
            .save(&paths.settings_path)
            .unwrap();
            make_nonempty_session().save(&paths.session_path).unwrap();
            let orig_session_bytes = std::fs::read(&paths.session_path).unwrap();

            // (a) Close with no changes.
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_a.clone()],
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        !a.config_pending && !a.settings.restore_session && !a.panes[0].loading
                    })
                })
            }));
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(app.settings_loaded);
                assert!(!app.session_snapshot_changed());
            });
            shutdown_main_window(main_win);
            assert_eq!(
                std::fs::read(&paths.session_path).unwrap(),
                orig_session_bytes,
                "closing with restore_session = false and no changes must preserve session.toml"
            );

            // (b) Press Enter on the unchanged address bar, then close -> bytes unchanged.
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_a.clone()],
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        !a.config_pending && !a.settings.restore_session && !a.panes[0].loading
                    })
                })
            }));
            let edit_hwnd = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].edit_hwnd());
            // SAFETY: `edit_hwnd` is our owned child address EDIT control.
            unsafe {
                let _ = SendMessageW(
                    edit_hwnd,
                    WM_KEYDOWN,
                    Some(WPARAM(usize::from(VK_RETURN.0))),
                    Some(LPARAM(0)),
                );
            }
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
            }));
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(app.user_interacted);
                assert!(
                    !app.session_snapshot_changed(),
                    "Enter on an unchanged address must not alter the persisted snapshot"
                );
            });
            shutdown_main_window(main_win);
            assert_eq!(
                std::fs::read(&paths.session_path).unwrap(),
                orig_session_bytes,
                "Enter on an unchanged address with restore disabled must preserve session.toml"
            );

            // (c) Navigate to a different folder -> snapshot differs -> saved on close.
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_a],
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        !a.config_pending && !a.settings.restore_session && !a.panes[0].loading
                    })
                })
            }));
            navigate_pane(0, path_b.clone(), true);
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.panes[0].loading))
            }));
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(app.session_snapshot_changed());
            });
            shutdown_main_window(main_win);
            let saved = SessionState::load(&paths.session_path);
            assert!(saved.existed);
            assert_eq!(saved.value.layout, LayoutMode::Single);
            assert_eq!(saved.value.panes.len(), 1);
            assert_eq!(saved.value.panes[0].tabs[0].path, path_b);
        }

        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn delayed_restore_skipped_after_shift_press_preserves_session_bytes() {
        use std::sync::{Condvar, Mutex};
        use windows::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT;
        use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_KEYDOWN};

        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-shift-delay-cfg", 0);
        let dir_placeholder = TempDir::create("qx-shift-delay-ph", 1);
        let dir_tab1 = TempDir::create("qx-shift-delay-t1", 2);
        let dir_tab2 = TempDir::create("qx-shift-delay-t2", 3);
        let path_ph = WidePath::from_os_str(dir_placeholder.0.as_os_str()).unwrap();
        let path_t1 = WidePath::from_os_str(dir_tab1.0.as_os_str()).unwrap();
        let path_t2 = WidePath::from_os_str(dir_tab2.0.as_os_str()).unwrap();
        let paths = ConfigPaths::in_dir(&cfg_dir.0);

        // Pre-populate a valid multi-tab, two-pane session.
        let saved_session = SessionState {
            layout: LayoutMode::TwoSideBySide,
            split_x: 0.44,
            split_y: 0.5,
            active_pane: 0,
            window: None,
            panes: vec![
                qx_core::config::SessionPane {
                    tabs: vec![
                        qx_core::config::SessionTab {
                            path: path_t1.clone(),
                            sort: qx_core::SortSpec::default(),
                        },
                        qx_core::config::SessionTab {
                            path: path_t2.clone(),
                            sort: qx_core::SortSpec::default(),
                        },
                    ],
                    active_tab: 1,
                    columns: qx_core::config::ColumnWidths::default(),
                },
                qx_core::config::SessionPane {
                    tabs: vec![qx_core::config::SessionTab {
                        path: path_t2,
                        sort: qx_core::SortSpec::default(),
                    }],
                    active_tab: 0,
                    columns: qx_core::config::ColumnWidths::default(),
                },
            ],
        };
        saved_session.save(&paths.session_path).unwrap();
        let orig_session_bytes = std::fs::read(&paths.session_path).unwrap();

        // Hold the startup read of `session.toml` until we have delivered Shift on the UI thread.
        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let gate_bg = Arc::clone(&gate);
        let session_path_bg = paths.session_path.clone();
        let config_hooks = qx_core::config_worker::ConfigTestHooks {
            read_hook: Some(Arc::new(move |p| {
                if p == session_path_bg {
                    let (lock, cvar) = &*gate_bg;
                    let mut st = lock.lock().unwrap();
                    st.0 = true; // entered session.toml read
                    cvar.notify_all();
                    while !st.1 {
                        st = cvar.wait(st).unwrap();
                    }
                }
                Ok(())
            })),
            ..Default::default()
        };

        let before = qx_win::LiveCounters::snapshot();
        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_ph.clone()],
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    config_hooks,
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            // Wait until the background worker is parked inside the startup read of session.toml.
            {
                let (lock, cvar) = &*gate;
                let mut st = lock.lock().unwrap();
                while !st.0 {
                    st = cvar.wait(st).unwrap();
                }
            }
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(app.config_pending);
            });

            // Deliver a Shift key press while the startup read is held.
            let pane0_hwnd = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].hwnd());
            // SAFETY: `pane0_hwnd` is our owned child window.
            unsafe {
                let _ = SendMessageW(
                    pane0_hwnd,
                    WM_KEYDOWN,
                    Some(WPARAM(usize::from(VK_SHIFT.0))),
                    Some(LPARAM(0)),
                );
            }

            // Release the startup read and let `StartupLoaded` finish on the UI thread.
            {
                let (lock, cvar) = &*gate;
                let mut st = lock.lock().unwrap();
                st.1 = true;
                cvar.notify_all();
            }
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.config_pending && !a.panes[0].loading)
                })
            }));

            // Late restore was skipped due to `user_interacted`, so nothing was applied and
            // the current snapshot still matches the startup placeholder baseline.
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(app.user_interacted);
                assert!(!app.session_snapshot_changed());
                assert_eq!(app.panes[0].path(), &path_ph);
            });

            shutdown_main_window(main_win);
        }

        assert_eq!(
            std::fs::read(&paths.session_path).unwrap(),
            orig_session_bytes,
            "Shift before a delayed restore followed by close must leave session.toml byte-identical"
        );
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn first_run_without_session_file_creates_it_on_close() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-first-run-cfg", 0);
        let dir_a = TempDir::create("qx-first-run-a", 1);
        let path_a = WidePath::from_os_str(dir_a.0.as_os_str()).unwrap();
        let paths = ConfigPaths::in_dir(&cfg_dir.0);
        let before = qx_win::LiveCounters::snapshot();
        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_a.clone()],
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.config_pending && !a.panes[0].loading)
                })
            }));
            APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                assert!(!app.saved_session_exists);
                assert!(!app.session_snapshot_changed());
            });
            shutdown_main_window(main_win);
        }
        let saved = SessionState::load(&paths.session_path);
        assert!(saved.existed, "first-run close must create session.toml");
        assert_eq!(saved.value.panes[0].tabs[0].path, path_a);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    fn single_tab_session(path: &WidePath, window: Option<WindowBounds>) -> SessionState {
        SessionState {
            layout: LayoutMode::Single,
            split_x: 0.5,
            split_y: 0.5,
            active_pane: 0,
            window,
            panes: vec![qx_core::config::SessionPane {
                tabs: vec![qx_core::config::SessionTab {
                    path: path.clone(),
                    sort: qx_core::SortSpec::default(),
                }],
                active_tab: 0,
                columns: qx_core::config::ColumnWidths::default(),
            }],
        }
    }

    fn assert_no_temp_files(dir: &std::path::Path) {
        let tmps: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .map(|e| e.file_name())
            .collect();
        assert!(tmps.is_empty(), "leftover temp files: {tmps:?}");
    }

    #[test]
    fn first_run_create_only_never_replaces_session_created_by_another_instance() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir_a = TempDir::create("qx-create-only-a", 1);
        let dir_other = TempDir::create("qx-create-only-other", 1);
        let path_a = WidePath::from_os_str(dir_a.0.as_os_str()).unwrap();
        let path_other = WidePath::from_os_str(dir_other.0.as_os_str()).unwrap();
        let other_bytes = single_tab_session(&path_other, None)
            .to_toml_string()
            .unwrap();
        let before = qx_win::LiveCounters::snapshot();

        // (a) The other instance creates session.toml before our shutdown check/inspection.
        // (b) It creates session.toml between our inspection and the no-replace rename.
        for between_inspection_and_rename in [false, true] {
            let cfg_dir = TempDir::create("qx-create-only-cfg", 0);
            let paths = ConfigPaths::in_dir(&cfg_dir.0);
            let mut config_hooks = qx_core::config_worker::ConfigTestHooks::default();
            if between_inspection_and_rename {
                let session_path = paths.session_path.clone();
                let bytes = other_bytes.clone();
                config_hooks.before_publish_hook = Some(Arc::new(move |p: &std::path::Path| {
                    if p == session_path {
                        std::fs::write(p, &bytes).unwrap();
                    }
                }));
            }
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path_a.clone()],
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    config_hooks,
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.config_pending && !a.panes[0].loading)
                })
            }));
            APP.with_borrow(|s| assert!(!s.as_ref().unwrap().saved_session_exists));
            if !between_inspection_and_rename {
                std::fs::write(&paths.session_path, &other_bytes).unwrap();
            }
            shutdown_main_window(main_win);

            assert_eq!(
                std::fs::read_to_string(&paths.session_path).unwrap(),
                other_bytes,
                "create-only save replaced another instance's session.toml \
                 (between_inspection_and_rename = {between_inspection_and_rename})"
            );
            assert_no_temp_files(&cfg_dir.0);
        }
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn cli_started_first_runs_never_replace_each_others_session() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-cli-first-cfg", 0);
        let dir_a = TempDir::create("qx-cli-first-a", 1);
        let dir_b = TempDir::create("qx-cli-first-b", 2);
        let paths = ConfigPaths::in_dir(&cfg_dir.0);
        let before = qx_win::LiveCounters::snapshot();
        let started = std::sync::Barrier::new(2);
        let a_closed = std::sync::Barrier::new(2);

        // Two live instances on an empty profile: each owns its thread (and so its own `APP`).
        let instance = |dir: &TempDir, layout: LayoutMode, first: bool| {
            let path = WidePath::from_os_str(dir.0.as_os_str()).unwrap();
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Single,
                    paths: vec![path],
                    cli_override: true,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref()
                        .is_some_and(|a| !a.config_pending && !a.panes[0].loading)
                })
            }));
            APP.with_borrow(|s| {
                assert!(
                    !s.as_ref().unwrap().saved_session_exists,
                    "a CLI start must still see that session.toml is absent"
                );
            });
            switch_layout(layout);
            pump_pending_messages();
            APP.with_borrow(|s| assert!(s.as_ref().unwrap().session_snapshot_changed()));
            started.wait();
            if !first {
                a_closed.wait();
            }
            shutdown_main_window(main_win);
            // A's bytes are read before B may close.
            let winner = first.then(|| std::fs::read(&paths.session_path).expect("A creates it"));
            if first {
                a_closed.wait();
            }
            winner
        };
        let winner = std::thread::scope(|scope| {
            let b = scope.spawn(|| instance(&dir_b, LayoutMode::Four, false));
            let winner = instance(&dir_a, LayoutMode::TwoSideBySide, true);
            b.join().unwrap();
            winner.unwrap()
        });
        let saved = SessionState::load(&paths.session_path);
        assert_eq!(
            saved.value.layout,
            LayoutMode::TwoSideBySide,
            "A's layout was saved"
        );
        assert_eq!(
            std::fs::read(&paths.session_path).unwrap(),
            winner,
            "B's close replaced the session.toml A created"
        );
        assert_no_temp_files(&cfg_dir.0);
        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn unchanged_restored_instance_never_overwrites_other_instance_save() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-two-inst-cfg", 0);
        let dir_a = TempDir::create("qx-two-inst-a", 1);
        let dir_b = TempDir::create("qx-two-inst-b", 2);
        let path_a = WidePath::from_os_str(dir_a.0.as_os_str()).unwrap();
        let path_b = WidePath::from_os_str(dir_b.0.as_os_str()).unwrap();
        let paths = ConfigPaths::in_dir(&cfg_dir.0);
        let window = Some(WindowBounds {
            left: 80,
            top: 60,
            width: 900,
            height: 600,
            maximized: false,
        });
        let original = single_tab_session(&path_a, window);
        let before = qx_win::LiveCounters::snapshot();

        let start_restored = |expect: &WidePath| {
            let main_win = create_main_window(
                StartupConfig {
                    cli_override: false,
                    config_paths: Some(paths.clone()),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        !a.config_pending && !a.panes[0].loading && a.panes[0].path() == expect
                    })
                })
            }));
            APP.with_borrow(|s| assert!(!s.as_ref().unwrap().session_snapshot_changed()));
            main_win
        };

        // Order 1: A restores; B changes and saves; then unchanged A closes -> B's bytes survive.
        original.save(&paths.session_path).unwrap();
        let main_a = start_restored(&path_a);
        single_tab_session(&path_b, window)
            .save(&paths.session_path)
            .unwrap();
        let b_bytes = std::fs::read(&paths.session_path).unwrap();
        shutdown_main_window(main_a);
        assert_eq!(
            std::fs::read(&paths.session_path).unwrap(),
            b_bytes,
            "unchanged instance A overwrote instance B's saved session"
        );

        // Order 2: unchanged A closes first (no write), then B (restored, changed) saves on close.
        original.save(&paths.session_path).unwrap();
        let orig_bytes = std::fs::read(&paths.session_path).unwrap();
        let main_a = start_restored(&path_a);
        shutdown_main_window(main_a);
        assert_eq!(std::fs::read(&paths.session_path).unwrap(), orig_bytes);
        let main_b = start_restored(&path_a);
        navigate_pane(0, path_b.clone(), true);
        assert!(wait_until(Duration::from_secs(5), || {
            APP.with_borrow(|s| {
                s.as_ref()
                    .is_some_and(|a| !a.panes[0].loading && a.panes[0].path() == &path_b)
            })
        }));
        shutdown_main_window(main_b);
        let saved = SessionState::load(&paths.session_path);
        assert_eq!(saved.value.panes[0].tabs[0].path, path_b);
        assert_no_temp_files(&cfg_dir.0);

        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }

    #[test]
    fn b1_first_frame_waits_for_delayed_restored_session_path() {
        let _lock = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_dir = TempDir::create("qx-b1-delay-cfg", 0);
        let placeholder_dir = TempDir::create("qx-b1-placeholder", 2);
        let restored_dir = TempDir::create("qx-b1-restored", 5);
        let placeholder_path = WidePath::from_os_str(placeholder_dir.0.as_os_str()).unwrap();
        let restored_path = WidePath::from_os_str(restored_dir.0.as_os_str()).unwrap();
        let paths = ConfigPaths::in_dir(&cfg_dir.0);
        let marks_path = cfg_dir.0.join("b1-marks.txt");

        Settings::default().save(&paths.settings_path).unwrap();
        SessionState {
            layout: LayoutMode::Single,
            split_x: 0.5,
            split_y: 0.5,
            active_pane: 0,
            window: None,
            panes: vec![SessionPane {
                tabs: vec![SessionTab {
                    path: restored_path.clone(),
                    sort: qx_core::SortSpec::default(),
                }],
                active_tab: 0,
                columns: ColumnWidths::default(),
            }],
        }
        .save(&paths.session_path)
        .unwrap();

        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_c = Arc::clone(&gate);
        let config_hooks = qx_core::config_worker::ConfigTestHooks {
            read_hook: Some(Arc::new(move |_| {
                let (lock, cvar) = &*gate_c;
                let mut open = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*open {
                    open = cvar.wait(open).unwrap_or_else(|e| e.into_inner());
                }
                Ok(())
            })),
            ..Default::default()
        };

        let probe = crate::perf::Probe::new_for_b1_test(
            marks_path.clone(),
            Some(restored_path.clone()),
            Some(1),
        );

        let before = qx_win::LiveCounters::snapshot();
        {
            let main_win = create_main_window(
                StartupConfig {
                    layout: LayoutMode::Four,
                    paths: vec![placeholder_path],
                    cli_override: false,
                    config_paths: Some(paths),
                    config_hooks,
                    perf_override: Some(probe),
                    ..StartupConfig::default()
                },
                false,
            )
            .unwrap();

            // Force-paint the placeholder 4-pane default layout while config read is delayed.
            // (`show = false` keeps the test window hidden, so send `WM_PAINT` directly to run
            // `list_pane_wndproc`'s real paint + B1 probe path.)
            let pane0 = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].hwnd());
            invalidate_rect(pane0, None);
            // SAFETY: `pane0` is our owned pane child window.
            unsafe {
                let _ = SendMessageW(pane0, WM_PAINT, None, None);
            }
            pump_pending_messages();

            // B1 `first_frame` must NOT be marked on the placeholder layout!
            assert!(APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                app.config_pending && !app.perf.as_ref().unwrap().first_frame_marked()
            }));
            assert!(
                !marks_path.exists()
                    || !std::fs::read_to_string(&marks_path)
                        .unwrap_or_default()
                        .contains("first_frame="),
                "first_frame must not fire on the placeholder layout"
            );

            // Release the delayed config read and verify `first_frame` fires ONLY after restore.
            let t_release_us = crate::perf::now_us();
            {
                let (lock, cvar) = &*gate;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
            assert!(wait_until(Duration::from_secs(5), || {
                APP.with_borrow(|s| {
                    s.as_ref().is_some_and(|a| {
                        !a.config_pending
                            && a.visible_panes == 1
                            && a.panes[0].path() == &restored_path
                            && !a.panes[0].loading
                    })
                })
            }));
            let restored_pane0 = APP.with_borrow(|s| s.as_ref().unwrap().panes[0].hwnd());
            invalidate_rect(restored_pane0, None);
            // SAFETY: `restored_pane0` is our owned pane child window.
            unsafe {
                let _ = SendMessageW(restored_pane0, WM_PAINT, None, None);
            }
            assert!(APP.with_borrow(|s| {
                s.as_ref()
                    .is_some_and(|a| a.perf.as_ref().is_some_and(|p| p.first_frame_marked()))
            }));

            let content = std::fs::read_to_string(&marks_path).unwrap();
            let first_frame_us: u128 = content
                .lines()
                .find_map(|l| l.strip_prefix("first_frame="))
                .expect("first_frame mark must be written after restored pane paints")
                .trim()
                .parse()
                .unwrap();
            assert!(
                first_frame_us >= t_release_us,
                "first_frame ({first_frame_us}) must occur at or after delayed config release ({t_release_us})"
            );

            shutdown_main_window(main_win);
        }

        qx_win::uia::disconnect_all();
        assert_eq!(qx_win::LiveCounters::snapshot(), before);
    }
}

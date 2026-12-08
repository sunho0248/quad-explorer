//! Main window, 1-4 pane layout management, splitter interaction, and message plumbing.
//!
//! All `unsafe` in `quad-explorer` is confined to Win32 window procedures and `WM_NOTIFY`
//! plumbing (`notify.rs`). `APP` (`RefCell<Option<App>>`) is NEVER held borrowed across any
//! Win32 call that can synchronously re-enter a window procedure (`SendMessageW`, `CreateWindowExW`,
//! `DestroyWindow`, `SetWindowPos`, `DeferWindowPos`, `RedrawWindow`, `UpdateWindow`).

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use qx_core::{IoPool, LayoutMode, LoadEvent, PaneLayout, Rect, SplitterAxis, WidePath};
use qx_win::user::{
    WindowSpec, adjust_window_rect_for_dpi, check_window_menu_radio, defer_window_positions,
    get_client_rect, get_dpi_for_window, get_vscroll_track_pos, invalidate_rect, is_key_down,
    lparam_point, post_message, post_quit_message, register_window_class, release_capture,
    run_message_loop, screen_to_client, send_notify, set_capture, set_focus, set_window_bounds,
    wparam_wheel_delta,
};
use qx_win::{Menu, OwnedWindow, PaintDc, SharedCursor, WideCString, WinError};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::Controls::NMHDR;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_BACK, VK_CONTROL, VK_DOWN, VK_F5, VK_NEXT, VK_PRIOR, VK_RETURN, VK_SHIFT, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CW_USEDEFAULT, DefWindowProcW, HTCLIENT, SB_BOTTOM, SB_LINEDOWN, SB_LINEUP,
    SB_PAGEDOWN, SB_PAGEUP, SB_THUMBPOSITION, SB_THUMBTRACK, SB_TOP, WINDOW_EX_STYLE, WM_APP,
    WM_CAPTURECHANGED, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NOTIFY,
    WM_PAINT, WM_SETCURSOR, WM_SIZE, WM_VSCROLL, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW,
};

use crate::list_pane::{PANE_CLASS_NAME, Pane};
use crate::notify::{
    NmGoUp, NmPaneActivated, NmRowActivated, PaneNotifyAction, QXN_GO_UP, QXN_PANE_ACTIVATED,
    QXN_ROW_ACTIVATED, decode_pane_notify, handle_query_text,
};
use crate::theme::Theme;

const MAIN_CLASS_NAME: &str = "QxMainWindow";
const WM_APP_LOADED: u32 = WM_APP + 1;

const CMD_EXIT: usize = 1001;
const CMD_LAYOUT_1: usize = 2001;
const CMD_LAYOUT_2H: usize = 2002;
const CMD_LAYOUT_2V: usize = 2003;
const CMD_LAYOUT_3: usize = 2004;
const CMD_LAYOUT_4: usize = 2005;

/// Startup configuration parsed from command-line arguments.
pub struct StartupConfig {
    pub layout: LayoutMode,
    pub paths: Vec<WidePath>,
}

struct App {
    main_hwnd: HWND,
    alive: Arc<AtomicBool>,
    theme: Theme,
    layout: PaneLayout,
    panes: Vec<Pane>,
    saved_paths: Vec<WidePath>,
    active_pane: usize,
    next_pane_id: usize,
    io_pool: IoPool,
    dragging_splitter: Option<SplitterAxis>,
    hover_splitter: Option<SplitterAxis>,
    client_w: i32,
    client_h: i32,
    cursor_we: SharedCursor,
    cursor_ns: SharedCursor,
    cursor_all: SharedCursor,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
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

fn build_menu_bar(initial_mode: LayoutMode) -> Result<Menu, WinError> {
    let mut bar = Menu::new_bar()?;

    let mut file_menu = Menu::new_popup()?;
    file_menu.append_string(CMD_EXIT, &to_wide_cstr("E&xit\tAlt+F4")?)?;
    bar.append_popup(file_menu, &to_wide_cstr("&File")?)?;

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

/// Creates the main window, initializes `APP` state and panes, and returns the owned main window.
fn create_main_window(config: StartupConfig, show: bool) -> Result<OwnedWindow, WinError> {
    register_classes()?;

    let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
    let ex_style = WINDOW_EX_STYLE::default();
    let (win_w, win_h) = adjust_window_rect_for_dpi(1280, 800, style, true, ex_style, 96);

    let main_class = to_wide_cstr(MAIN_CLASS_NAME)?;
    let main_title = to_wide_cstr("quad-explorer")?;
    let mut main_window = OwnedWindow::create(&WindowSpec {
        ex_style,
        class_name: &main_class,
        title: &main_title,
        style,
        x: CW_USEDEFAULT,
        y: CW_USEDEFAULT,
        width: win_w,
        height: win_h,
        parent: None,
        child_id: None,
        create_param: None,
    })?;

    let menu_bar = build_menu_bar(config.layout)?;
    main_window.set_menu(menu_bar)?;

    let main_hwnd = main_window.hwnd();
    let dpi = get_dpi_for_window(main_hwnd);
    let theme = Theme::for_dpi(dpi)?;
    let client = get_client_rect(main_hwnd);
    let client_w = (client.right - client.left).max(0);
    let client_h = (client.bottom - client.top).max(0);

    let alive = Arc::new(AtomicBool::new(true));
    let wake_alive = Arc::clone(&alive);
    let raw_hwnd = main_hwnd.0 as usize;
    let io_pool = IoPool::new(qx_core::io_pool::DEFAULT_IO_WORKERS, move || {
        if wake_alive.load(Ordering::Acquire) {
            post_message(
                HWND(raw_hwnd as *mut core::ffi::c_void),
                WM_APP_LOADED,
                WPARAM(0),
                LPARAM(0),
            );
        }
    })
    .map_err(|_| WinError(1))?;

    let mut saved_paths = config.paths;
    let default_dir = WidePath::default_start_dir();
    while saved_paths.len() < 4 {
        saved_paths.push(default_dir.clone());
    }

    let layout = PaneLayout::new(config.layout);
    let geom = layout.compute(client_w, client_h, theme.splitter_px);

    // Create initial panes BEFORE installing `APP` in thread-local storage (zero re-entrancy).
    let mut panes = Vec::with_capacity(geom.panes.len());
    let mut next_pane_id = 1usize;
    for (idx, &r) in geom.panes.iter().enumerate() {
        let path = saved_paths
            .get(idx)
            .cloned()
            .unwrap_or_else(|| default_dir.clone());
        let mut pane = Pane::create(
            next_pane_id,
            main_hwnd,
            to_win_rect(r),
            path.clone(),
            idx == 0,
        )?;
        let gen_id = pane.begin_navigate(path.clone());
        pane.cancel = Some(io_pool.submit(pane.id, gen_id, path));
        panes.push(pane);
        next_pane_id += 1;
    }

    let app = App {
        main_hwnd,
        alive,
        theme,
        layout,
        panes,
        saved_paths,
        active_pane: 0,
        next_pane_id,
        io_pool,
        dragging_splitter: None,
        hover_splitter: None,
        client_w,
        client_h,
        cursor_we: SharedCursor::size_we()?,
        cursor_ns: SharedCursor::size_ns()?,
        cursor_all: SharedCursor::size_all()?,
    };

    APP.with_borrow_mut(|slot| *slot = Some(app));
    if show {
        main_window.show();
    }
    Ok(main_window)
}

/// Entry point for the interactive GUI application.
pub fn run(config: StartupConfig) -> Result<(), WinError> {
    let _main_window = create_main_window(config, true)?;
    run_message_loop();
    // Ensure APP is cleared if loop ended unexpectedly before WM_DESTROY.
    let leftover = APP.with_borrow_mut(|slot| slot.take());
    drop(leftover);
    Ok(())
}

/// Switches between 1-4 pane layouts, creating or destroying pane windows OUTSIDE any `APP` borrow.
fn switch_layout(new_mode: LayoutMode) {
    // Phase 1: Inspect current state, pop any excess panes (to drop outside borrow), and compute
    // specs for any newly needed panes.
    let plan = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        if app.layout.mode == new_mode && app.panes.len() == new_mode.pane_count() {
            return None;
        }
        // Snapshot current paths so toggling 4 -> 1 -> 4 preserves each pane's folder.
        for (i, p) in app.panes.iter().enumerate() {
            if i < app.saved_paths.len() {
                app.saved_paths[i] = p.path.clone();
            }
        }
        app.layout.set_mode(new_mode);
        let target_count = new_mode.pane_count();
        let geom = app
            .layout
            .compute(app.client_w, app.client_h, app.theme.splitter_px);

        let mut removed = Vec::new();
        while app.panes.len() > target_count {
            if let Some(mut p) = app.panes.pop() {
                p.cancel_load();
                app.io_pool.cancel_pane(p.id);
                removed.push(p);
            }
        }

        let mut to_create = Vec::new();
        let current_len = app.panes.len();
        for idx in current_len..target_count {
            let id = app.next_pane_id;
            app.next_pane_id += 1;
            let path = app
                .saved_paths
                .get(idx)
                .cloned()
                .unwrap_or_else(WidePath::default_start_dir);
            let rc = geom.panes.get(idx).copied().unwrap_or_default();
            to_create.push((id, path, to_win_rect(rc)));
        }

        if app.active_pane >= target_count {
            app.active_pane = target_count.saturating_sub(1);
        }
        for (i, p) in app.panes.iter_mut().enumerate() {
            p.set_active(i == app.active_pane);
        }

        Some((app.main_hwnd, removed, to_create))
    });

    let Some((main_hwnd, removed, to_create)) = plan else {
        return;
    };

    check_window_menu_radio(
        main_hwnd,
        CMD_LAYOUT_1 as u32,
        CMD_LAYOUT_4 as u32,
        layout_to_cmd(new_mode),
    );

    // Phase 2: Drop removed panes (calls `DestroyWindow`) and create new panes (calls `CreateWindowExW`)
    // completely OUTSIDE any `APP` borrow.
    drop(removed);

    let mut created = Vec::with_capacity(to_create.len());
    for (id, path, rc) in to_create {
        match Pane::create(id, main_hwnd, rc, path, false) {
            Ok(p) => created.push(p),
            Err(e) => log::error!("failed to create pane window: {e}"),
        }
    }

    // Phase 3: Attach newly created panes, submit their folder loads, and collect window moves.
    let (moves, to_invalidate) = APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return (Vec::new(), Vec::new());
        };
        for mut pane in created {
            let path = pane.path.clone();
            let gen_id = pane.begin_navigate(path.clone());
            pane.cancel = Some(app.io_pool.submit(pane.id, gen_id, path));
            app.panes.push(pane);
        }
        for (i, p) in app.panes.iter_mut().enumerate() {
            p.set_active(i == app.active_pane);
        }
        let geom = app
            .layout
            .compute(app.client_w, app.client_h, app.theme.splitter_px);
        let moves: Vec<(HWND, RECT)> = app
            .panes
            .iter()
            .zip(geom.panes.iter())
            .map(|(p, &r)| (p.hwnd(), to_win_rect(r)))
            .collect();
        let inv: Vec<HWND> = app.panes.iter().map(Pane::hwnd).collect();
        (moves, inv)
    });

    // Phase 4: Reposition child windows and trigger repaint OUTSIDE any `APP` borrow.
    defer_window_positions(&moves);
    invalidate_rect(main_hwnd, None);
    for h in to_invalidate {
        invalidate_rect(h, None);
    }
}

/// Repositions all active panes to match the current `PaneLayout` and client size.
fn reposition_panes() {
    let (main_hwnd, moves) = APP.with_borrow(|slot| {
        let Some(app) = slot.as_ref() else {
            return (HWND::default(), Vec::new());
        };
        let geom = app
            .layout
            .compute(app.client_w, app.client_h, app.theme.splitter_px);
        let moves: Vec<(HWND, RECT)> = app
            .panes
            .iter()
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

/// Navigates pane at `pane_index` to `new_path`, cancelling any previous in-flight load.
fn navigate_pane(pane_index: usize, new_path: WidePath) {
    let hwnd_to_inv = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        let pane = app.panes.get_mut(pane_index)?;
        let gen_id = pane.begin_navigate(new_path.clone());
        pane.cancel = Some(app.io_pool.submit(pane.id, gen_id, new_path.clone()));
        if pane_index < app.saved_paths.len() {
            app.saved_paths[pane_index] = new_path;
        }
        Some(pane.hwnd())
    });
    if let Some(h) = hwnd_to_inv {
        invalidate_rect(h, None);
    }
}

fn drain_io_events() {
    let mut syncs = Vec::new();
    APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return;
        };
        while let Some(ev) = app.io_pool.try_recv() {
            match ev {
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
                    if let Some(p) = app.panes.iter_mut().find(|p| p.id == pane_id)
                        && let Some(s) =
                            p.apply_complete(generation, chunk, was_streamed, &app.theme)
                    {
                        syncs.push(s);
                    }
                }
                LoadEvent::Error {
                    pane_id,
                    generation,
                    error,
                } => {
                    if let Some(p) = app.panes.iter_mut().find(|p| p.id == pane_id)
                        && let Some(s) = p.apply_error(generation, &error.to_string(), &app.theme)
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
}

fn try_handle_layout_shortcut(vk: u16) -> Option<usize> {
    if !is_key_down(VK_CONTROL.0) {
        return None;
    }
    let shift = is_key_down(VK_SHIFT.0);
    match vk {
        0x31 => Some(CMD_LAYOUT_1),
        0x32 if shift => Some(CMD_LAYOUT_2V),
        0x32 => Some(CMD_LAYOUT_2H),
        0x33 => Some(CMD_LAYOUT_3),
        0x34 => Some(CMD_LAYOUT_4),
        _ => None,
    }
}

fn activate_pane(pane_index: usize) {
    let dirty = APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return Vec::new();
        };
        if pane_index >= app.panes.len() {
            return Vec::new();
        }
        app.active_pane = pane_index;
        let mut changed = Vec::new();
        for (i, p) in app.panes.iter_mut().enumerate() {
            if p.set_active(i == pane_index) {
                changed.push(p.hwnd());
            }
        }
        changed
    });
    for h in dirty {
        invalidate_rect(h, None);
    }
}

extern "system" fn main_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => {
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
            APP.with_borrow(|slot| {
                let Ok(paint_dc) = PaintDc::begin(hwnd) else {
                    return;
                };
                let Some(app) = slot.as_ref() else {
                    return;
                };
                // Fill any exposed background/splitter area (child panes are clipped via WS_CLIPCHILDREN).
                let full = RECT {
                    left: 0,
                    top: 0,
                    right: app.client_w,
                    bottom: app.client_h,
                };
                paint_dc.fill_rect(full, &app.theme.splitter_brush);

                if let Some(active_axis) = app.dragging_splitter.or(app.hover_splitter) {
                    let geom =
                        app.layout
                            .compute(app.client_w, app.client_h, app.theme.splitter_px);
                    for s in &geom.splitters {
                        let highlighted =
                            active_axis == SplitterAxis::Both || s.axis == active_axis;
                        if highlighted {
                            paint_dc
                                .fill_rect(to_win_rect(s.rect), &app.theme.splitter_active_brush);
                        }
                    }
                }
            });
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let hit_code = (lp.0 & 0xFFFF) as u32;
            if hit_code == HTCLIENT {
                let cursor = APP.with_borrow(|slot| {
                    let app = slot.as_ref()?;
                    let axis = app.dragging_splitter.or(app.hover_splitter)?;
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
            let pt = lparam_point(lp);
            let (dragged, hover_changed) = APP.with_borrow_mut(|slot| {
                let Some(app) = slot.as_mut() else {
                    return (false, false);
                };
                if let Some(axis) = app.dragging_splitter {
                    app.layout.drag_splitter(
                        axis,
                        pt.x,
                        pt.y,
                        app.client_w,
                        app.client_h,
                        app.theme.splitter_px,
                    );
                    return (true, false);
                }
                let hit = app.layout.hit_test_splitter(
                    pt.x,
                    pt.y,
                    app.client_w,
                    app.client_h,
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
            let started = APP.with_borrow_mut(|slot| {
                let Some(app) = slot.as_mut() else {
                    return false;
                };
                if let Some(axis) = app.layout.hit_test_splitter(
                    pt.x,
                    pt.y,
                    app.client_w,
                    app.client_h,
                    app.theme.splitter_px,
                ) {
                    app.dragging_splitter = Some(axis);
                    true
                } else {
                    false
                }
            });
            if started {
                set_capture(hwnd);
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
                    app.client_h,
                    app.theme.splitter_px,
                ) {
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
            let was_dragging = APP.with_borrow_mut(|slot| {
                slot.as_mut()
                    .and_then(|app| app.dragging_splitter.take())
                    .is_some()
            });
            if was_dragging {
                if msg == WM_LBUTTONUP {
                    release_capture();
                }
                invalidate_rect(hwnd, None);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wp.0 & 0xFFFF;
            match cmd {
                CMD_EXIT => {
                    post_message(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                CMD_LAYOUT_1 => switch_layout(LayoutMode::Single),
                CMD_LAYOUT_2H => switch_layout(LayoutMode::TwoSideBySide),
                CMD_LAYOUT_2V => switch_layout(LayoutMode::TwoStacked),
                CMD_LAYOUT_3 => switch_layout(LayoutMode::Three),
                CMD_LAYOUT_4 => switch_layout(LayoutMode::Four),
                _ => {}
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if let Some(cmd) = try_handle_layout_shortcut(wp.0 as u16) {
                post_message(hwnd, WM_COMMAND, WPARAM(cmd), LPARAM(0));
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
                let geom = app
                    .layout
                    .compute(app.client_w, app.client_h, app.theme.splitter_px);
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
            let syncs = APP.with_borrow_mut(|slot| {
                let Some(app) = slot.as_mut() else {
                    return Vec::new();
                };
                if let Ok(new_theme) = Theme::for_dpi(new_dpi.max(96)) {
                    app.theme = new_theme;
                }
                app.panes
                    .iter_mut()
                    .map(|p| p.on_dpi_changed(&app.theme))
                    .collect::<Vec<_>>()
            });
            if let Some(rc) = suggested {
                set_window_bounds(hwnd, rc);
            }
            reposition_panes();
            for s in syncs {
                s.apply();
                invalidate_rect(s.hwnd, None);
            }
            LRESULT(0)
        }
        WM_APP_LOADED => {
            drain_io_events();
            LRESULT(0)
        }
        WM_NOTIFY => {
            // Decode and validate notification strictly per docs/architecture.md §1.3 while
            // borrowing `APP` only to inspect pane HWNDs and row counts, then act OUTSIDE the borrow.
            let action = APP.with_borrow(|slot| {
                let app = slot.as_ref()?;
                let hwnds: Vec<HWND> = app.panes.iter().map(Pane::hwnd).collect();
                let counts: Vec<usize> = app.panes.iter().map(|p| p.view.len()).collect();
                // SAFETY: `lp` is the `WM_NOTIFY` payload; `handle_query_text` and
                // `decode_pane_notify` read only `NMHDR` first and check `hwndFrom`, `code`,
                // pointers, capacity, and indices before reading or writing payload fields.
                if unsafe {
                    handle_query_text(lp, &hwnds, &counts, 3, |pane_idx, row, col| {
                        let pane = app.panes.get(pane_idx)?;
                        let entry_idx = pane.view.entry_index(row)?;
                        let entry = pane.listing.get(entry_idx)?;
                        match col {
                            0 => Some(pane.listing.name_utf16(entry).to_vec()),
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
                        activate_pane(pane_index);
                    }
                    PaneNotifyAction::RowActivated { pane_index, row } => {
                        activate_pane(pane_index);
                        let target = APP.with_borrow(|slot| {
                            slot.as_ref()?
                                .panes
                                .get(pane_index)?
                                .subfolder_path_for_row(row)
                        });
                        if let Some(sub) = target {
                            navigate_pane(pane_index, sub);
                        }
                    }
                    PaneNotifyAction::GoUp { pane_index } => {
                        let parent = APP.with_borrow(|slot| {
                            slot.as_ref()?.panes.get(pane_index)?.path.parent()
                        });
                        if let Some(p) = parent {
                            navigate_pane(pane_index, p);
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // Take `App` out of `APP` BEFORE dropping so its child `DestroyWindow` / `IoPool` join
            // never runs while `APP` is borrowed.
            let taken = APP.with_borrow_mut(|slot| {
                if let Some(app) = slot.as_ref() {
                    app.alive.store(false, Ordering::Release);
                }
                slot.take()
            });
            drop(taken);
            post_quit_message(0);
            LRESULT(0)
        }
        _ => {
            // SAFETY: Standard Win32 default message processing.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}

extern "system" fn list_pane_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => {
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
            APP.with_borrow_mut(|slot| {
                if let Some(app) = slot.as_mut()
                    && let Some(pane) = app.panes.iter_mut().find(|p| p.hwnd() == hwnd)
                {
                    pane.paint(&app.theme);
                } else {
                    let _ = PaintDc::begin(hwnd);
                }
            });
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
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
                let next_y = match code {
                    c if c == SB_LINEUP.0 as u32 => pane.scroll_y.saturating_sub(line),
                    c if c == SB_LINEDOWN.0 as u32 => pane.scroll_y.saturating_add(line),
                    c if c == SB_PAGEUP.0 as u32 => pane.scroll_y.saturating_sub(page),
                    c if c == SB_PAGEDOWN.0 as u32 => pane.scroll_y.saturating_add(page),
                    c if c == SB_TOP.0 as u32 => 0,
                    c if c == SB_BOTTOM.0 as u32 => pane.max_scroll_y(&app.theme),
                    c if c == SB_THUMBTRACK.0 as u32 || c == SB_THUMBPOSITION.0 as u32 => {
                        track_pos.unwrap_or(pane.scroll_y)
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
            let pt = lparam_point(lp);
            let notify_target = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                let main_hwnd = app.main_hwnd;
                let pane = app.panes.iter_mut().find(|p| p.hwnd() == hwnd)?;
                let hit = pane.hit_test_row(pt.y, &app.theme);
                let sync = pane.select_row(hit, &app.theme);
                Some((main_hwnd, pane.id, sync))
            });
            set_focus(hwnd);
            if let Some((parent, id, sync)) = notify_target {
                if let Some(s) = sync {
                    s.apply();
                }
                invalidate_rect(hwnd, None);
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
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let pt = lparam_point(lp);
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
        WM_KEYDOWN => {
            let vk = wp.0 as u16;
            if let Some(cmd) = try_handle_layout_shortcut(vk) {
                let main = APP.with_borrow(|slot| slot.as_ref().map(|a| a.main_hwnd));
                if let Some(m) = main {
                    post_message(m, WM_COMMAND, WPARAM(cmd), LPARAM(0));
                }
                return LRESULT(0);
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
                    let row = pane.selected_row?;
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
                let target = APP.with_borrow(|slot| {
                    let app = slot.as_ref()?;
                    let idx = app.panes.iter().position(|p| p.hwnd() == hwnd)?;
                    Some((idx, app.panes[idx].path.clone()))
                });
                if let Some((idx, path)) = target {
                    navigate_pane(idx, path);
                }
                return LRESULT(0);
            }
            let moved = APP.with_borrow_mut(|slot| {
                let app = slot.as_mut()?;
                let pane = app.panes.iter_mut().find(|p| p.hwnd() == hwnd)?;
                let count = pane.view.len();
                if count == 0 {
                    return None;
                }
                let page_rows =
                    (pane.list_height(&app.theme) / app.theme.row_height).max(1) as usize;
                let next_row = match vk {
                    k if k == VK_DOWN.0 => {
                        Some(pane.selected_row.map_or(0, |r| (r + 1).min(count - 1)))
                    }
                    k if k == VK_UP.0 => Some(pane.selected_row.map_or(0, |r| r.saturating_sub(1))),
                    k if k == VK_NEXT.0 => Some(
                        pane.selected_row
                            .map_or(0, |r| (r + page_rows).min(count - 1)),
                    ),
                    k if k == VK_PRIOR.0 => {
                        Some(pane.selected_row.map_or(0, |r| r.saturating_sub(page_rows)))
                    }
                    _ => None,
                };
                next_row.map(|r| pane.select_row(Some(r), &app.theme))
            });
            if let Some(sync) = moved {
                if let Some(s) = sync {
                    s.apply();
                }
                invalidate_rect(hwnd, None);
                return LRESULT(0);
            }
            // SAFETY: Default key handling.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        _ => {
            // SAFETY: Standard Win32 default message processing.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };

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

    #[test]
    fn open_close_panes_and_folders_returns_debug_counters_to_baseline() {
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
                },
                false,
            )
            .unwrap();

            // Wait for initial 4-pane loads to arrive and paint + blit-scroll each pane.
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                pump_pending_messages();
                let all_done = APP.with_borrow(|slot| {
                    slot.as_ref()
                        .is_some_and(|a| a.panes.iter().all(|p| !p.loading))
                });
                if all_done {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }

            // Exercise painting, blit scrolling down and up, navigating folders, and switching
            // layouts (opening and closing panes) repeatedly.
            let modes = [
                LayoutMode::Single,
                LayoutMode::TwoSideBySide,
                LayoutMode::TwoStacked,
                LayoutMode::Three,
                LayoutMode::Four,
            ];
            for round in 0..15usize {
                for &mode in &modes {
                    switch_layout(mode);
                    let (target_path, expected_rows) = if round % 2 == 0 {
                        (path_b.clone(), 250usize)
                    } else {
                        (path_a.clone(), 120usize)
                    };
                    navigate_pane(0, target_path);

                    // Wait for pane 0's folder rows to load before exercising blit scrolling.
                    let load_deadline = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < load_deadline {
                        pump_pending_messages();
                        let loaded = APP.with_borrow(|slot| {
                            slot.as_ref()
                                .and_then(|a| a.panes.first())
                                .is_some_and(|p| !p.loading && p.view.len() == expected_rows)
                        });
                        if loaded {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }

                    // Exercise back buffer allocation & verify BOTH down and up blit scrolling ran.
                    let syncs = APP.with_borrow_mut(|slot| {
                        let mut out = Vec::new();
                        let app = slot.as_mut().unwrap();
                        let p = app.panes.first_mut().unwrap();
                        assert_eq!(p.view.len(), expected_rows, "pane 0 rows did not load");
                        out.push(p.on_resize(600, 400, &app.theme));
                        p.paint(&app.theme);
                        assert!(!p.last_paint_was_blit, "initial paint after resize is full");

                        let down_sync = p
                            .set_scroll_y(44, &app.theme)
                            .expect("scroll down to 44 must change scroll_y");
                        assert_eq!(p.scroll_y, 44);
                        out.push(down_sync);
                        p.paint(&app.theme);
                        assert!(p.last_paint_was_blit, "scroll down must use blit scrolling");

                        let up_sync = p
                            .set_scroll_y(22, &app.theme)
                            .expect("scroll up to 22 must change scroll_y");
                        assert_eq!(p.scroll_y, 22);
                        out.push(up_sync);
                        p.paint(&app.theme);
                        assert!(p.last_paint_was_blit, "scroll up must use blit scrolling");
                        out
                    });
                    for s in syncs {
                        s.apply();
                    }
                    pump_pending_messages();
                }
            }

            // Verify `apply_cancelled` ignores superseded generations and clears loading state for
            // the current generation so a pane never stays stuck on "Loading...".
            APP.with_borrow_mut(|slot| {
                let app = slot.as_mut().unwrap();
                let p = app.panes.first_mut().unwrap();
                let cur_gen = p.begin_navigate(path_a.clone());
                assert!(p.loading);
                assert!(
                    p.apply_cancelled(cur_gen.wrapping_sub(1), &app.theme)
                        .is_none(),
                    "superseded Cancelled must be ignored"
                );
                assert!(p.loading);
                assert!(
                    p.apply_cancelled(cur_gen, &app.theme).is_some(),
                    "current-generation Cancelled must clear Loading state"
                );
                assert!(!p.loading);
                assert!(p.error_text.is_some());
            });

            // Explicitly destroy the main window and drain WM_DESTROY / WM_QUIT.
            drop(main_win);
            pump_pending_messages();
            let leftover = APP.with_borrow_mut(|slot| slot.take());
            drop(leftover);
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
    }
}

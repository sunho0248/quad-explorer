//! Custom-drawn, virtualized GDI file list pane with per-pane tabs, address bar,
//! navigation buttons, slow-network banner, and blit scrolling (docs/architecture.md §1, §2.2, §2.4).

use qx_core::{
    CancelToken, ColumnWidths, DeltaUpdate, Listing, PaneTabs, SortColumn, SortSpec, Tab,
    TypeToFind, View, Watch, WidePath,
    config::{MAX_COL_WIDTH, MIN_COL_WIDTH},
    watcher::WATCH_MAX_DELTA_NAMES,
};
use qx_win::fs::filetime_to_local_parts;
use qx_win::text::equals_ignore_case;
use qx_win::user::{
    WindowSpec, get_client_rect, invalidate_rect, set_vscroll_info, set_window_bounds,
    subclass_window,
};
use qx_win::{
    BackBuffer, MemDc, OwnedWindow, PaintDc, TimerGuard, WideCStr, WideCString, WinError,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    ES_AUTOHSCROLL, WINDOW_EX_STYLE, WNDPROC, WS_BORDER, WS_CHILD, WS_CLIPCHILDREN,
    WS_CLIPSIBLINGS, WS_VISIBLE, WS_VSCROLL,
};

use crate::icons::{IconCache, RowIcon};
use crate::theme::Theme;

/// System-image-list icons a paint left to draw: `(list, index, x, y)`.
type DeferredIcons = Vec<(qx_win::shell::SysImageList, i32, i32, i32)>;

#[cfg(test)]
thread_local! {
    /// Called before each deferred icon draw, where `ImageList_Draw` may pump messages.
    pub static BEFORE_ICON_DRAW: std::cell::Cell<Option<fn()>> = const { std::cell::Cell::new(None) };
}

/// The end of a `Pane::paint` that must run with `APP` released: `ImageList_Draw` on the shell's
/// system image list can pump COM messages, which re-enter our window procedures.
pub struct PendingPaint {
    paint_dc: PaintDc,
    back_buffer: BackBuffer,
    clip: RECT,
    icons: DeferredIcons,
    w: i32,
    h: i32,
}

impl PendingPaint {
    /// Draws the deferred icons into the back buffer, presents it, and ends the paint. Returns
    /// the back buffer for `Pane::restore_back_buffer`.
    pub fn finish(self) -> BackBuffer {
        let Self {
            paint_dc,
            back_buffer,
            clip,
            icons,
            w,
            h,
        } = self;
        let dc = back_buffer.dc();
        {
            let _saved = dc.save();
            dc.intersect_clip_rect(clip);
            for (list, index, x, y) in icons {
                #[cfg(test)]
                if let Some(hook) = BEFORE_ICON_DRAW.get() {
                    hook();
                }
                list.draw(dc, index, x, y);
            }
        }
        paint_dc.present_from(dc, w, h);
        drop(paint_dc);
        back_buffer
    }
}

/// Window class name for custom virtualized list panes.
pub const PANE_CLASS_NAME: &str = "QxListPane";

/// Win32 timer ID used for the one-shot 2 s slow-network banner per pane.
pub const SLOW_NET_TIMER_ID: usize = 1;

/// Default delay before a pending network load displays `"Connecting to \\server..."` (§2.2).
pub const DEFAULT_SLOW_NET_MS: u32 = 2_000;

const WHEEL_DELTA: i32 = 120;
const SCROLL_ROWS_PER_NOTCH: i32 = 3;

/// Scrollbar state snapshot applied OUTSIDE any `RefCell` borrow.
#[derive(Debug, Clone, Copy)]
pub struct ScrollSync {
    pub hwnd: HWND,
    pub max_range: i32,
    pub page: u32,
    pub pos: i32,
}

impl ScrollSync {
    pub fn apply(self) {
        set_vscroll_info(self.hwnd, self.max_range, self.page, self.pos);
    }
}

/// Deferred Win32 child-control updates applied strictly OUTSIDE any `APP` borrow (§1.3).
pub struct PaneUiSync {
    pub scroll: Option<ScrollSync>,
    pub address_rect: Option<(HWND, RECT)>,
    pub address_text: Option<(HWND, WideCString)>,
    pub invalidate: Option<HWND>,
}

impl PaneUiSync {
    pub fn apply(self) {
        if let Some((h, rc)) = self.address_rect {
            set_window_bounds(h, rc);
        }
        if let Some((h, text)) = self.address_text {
            // SAFETY: `h` is our owned child EDIT HWND and `text` is validated NUL-terminated UTF-16.
            let _ = unsafe {
                windows::Win32::UI::WindowsAndMessaging::SetWindowTextW(
                    h,
                    windows::core::PCWSTR(text.as_slice_with_nul().as_ptr()),
                )
            };
        }
        if let Some(s) = self.scroll {
            s.apply();
        }
        if let Some(h) = self.invalidate {
            invalidate_rect(h, None);
        }
    }
}

/// Geometry of the navigation strip inside a pane.
#[derive(Debug, Clone, Copy)]
pub struct NavBarRects {
    pub back: RECT,
    pub forward: RECT,
    pub up: RECT,
    pub address_edit: RECT,
    pub status: RECT,
}

/// Plain-value DPI metrics used to lay out the pane navigation bar without borrowing `Theme`.
#[derive(Debug, Clone, Copy)]
pub struct NavBarMetrics {
    pub dpi: u32,
    pub tab_bar_height: i32,
    pub nav_bottom: i32,
    pub nav_btn_w: i32,
}

impl NavBarMetrics {
    pub fn from_theme(theme: &Theme) -> Self {
        Self {
            dpi: theme.dpi,
            tab_bar_height: theme.tab_bar_height,
            nav_bottom: theme.nav_bottom,
            nav_btn_w: theme.nav_btn_w,
        }
    }
}

/// Semantic click target inside a pane's client area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneHit {
    Tab(usize),
    CloseTab(usize),
    NewTab,
    Back,
    Forward,
    Up,
    CancelSlow,
    LoadDeferred,
    ColumnDivider(SortColumn),
    Column(SortColumn),
    Row(usize),
    Empty,
}

fn rect_contains(rc: RECT, x: i32, y: i32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

/// Reconciliation work buffered from `WatchEvent`s that arrived while baseline enumeration ran.
pub enum PendingWatchReconcile {
    FullRefresh,
    Delta(Vec<Vec<u16>>),
}

/// Active inline-rename `EDIT` control owned by a `Pane`.
///
/// Always take this out of `APP` before dropping so `DestroyWindow` never re-enters `APP`.
pub struct InlineRename {
    pub edit: OwnedWindow,
    pub orig_proc: WNDPROC,
    pub old_name: Vec<u16>,
    pub parent_path: WidePath,
    pub capture_id: u64,
    /// `None` while off-UI-thread identity capture is still in flight; `Some(id)` once captured.
    pub expected_identity: Option<Option<qx_core::file_ops::VerifiedIdentity>>,
}

impl Drop for InlineRename {
    fn drop(&mut self) {
        if let Some(orig) = self.orig_proc.take() {
            // SAFETY: Restores the original EDIT WNDPROC before `edit` destroys its HWND.
            unsafe {
                qx_win::user::restore_wndproc(self.edit.hwnd(), orig);
            }
        }
    }
}

/// One pane inside the main window, owning its child window, address-bar `EDIT`, tabs, watch,
/// and double-buffered GDI surface.
///
/// Field drop order is intentional: `slow_timer`, `watch`, `back_buffer`, `rename_edit`, and
/// `address_edit` release cleanly BEFORE `window` (`DestroyWindow`) drops.
pub struct Pane {
    pub id: usize,
    /// UI Automation provider, created on the first `WM_GETOBJECT` (no client: no cost).
    pub uia: Option<qx_win::uia::UiaRoot>,
    /// Selection changed since the last paint: announce it to UIA clients after painting.
    pub uia_selection_pending: bool,
    /// UIA Invoke request waiting for `WM_APP_UIA_INVOKE`: the item, checked again on arrival.
    pub uia_invoke: Option<qx_win::uia::UiaItem>,
    /// (tab id, generation, rows, sort) last announced to UIA clients.
    pub uia_shape: (u64, u64, usize, SortSpec),
    pub slow_timer: Option<TimerGuard>,
    pub watch: Option<Watch>,
    pub cancel: Option<CancelToken>,
    pub back_buffer: Option<BackBuffer>,
    pub rename_edit: Option<InlineRename>,
    pub address_edit: OwnedWindow,
    pub orig_edit_proc: WNDPROC,
    pub window: OwnedWindow,
    pub tabs: PaneTabs,
    pub generation: u64,
    pub delta_seq: u64,
    pub delta_in_flight: bool,
    #[cfg(test)]
    pub dropped_stale_deltas: usize,
    pub loading: bool,
    pub refresh_in_background: bool,
    pub pending_watch_names: Vec<Vec<u16>>,
    pub pending_watch_full_refresh: bool,
    pub slow_connecting: bool,
    pub slow_server_label: Option<Vec<u16>>,
    /// True when a restored network path was deferred at startup (§2.5) so startup never touches
    /// the network; cleared on refresh, Load click, or navigation.
    pub deferred_network: bool,
    /// Per-pane logical (96-DPI) widths for Size, Modified, and Type columns.
    pub column_widths: ColumnWidths,
    pub visible: bool,
    pub type_to_find: TypeToFind,
    pub active: bool,
    /// Internal drag-and-drop highlight: `None` = none, `Some(None)` = whole pane, `Some(Some(row))` = folder row.
    pub drop_highlight: Option<Option<usize>>,
    pub last_painted_scroll_y: Option<i32>,
    #[cfg(test)]
    pub last_paint_was_blit: bool,
    pub full_repaint: bool,
    pub client_w: i32,
    pub client_h: i32,
    pub wheel_accum: i32,
}

impl Pane {
    /// Creates a new pane window and its subclassed Win32 `EDIT` address bar.
    ///
    /// # Safety
    /// `edit_wndproc` must be a valid Win32 window procedure for the lifetime of the pane, and
    /// `edit_font` must remain alive while assigned to the `EDIT` control.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn create(
        id: usize,
        parent: HWND,
        rect: RECT,
        first_tab: Tab,
        active: bool,
        nav_metrics: NavBarMetrics,
        edit_font: windows::Win32::Graphics::Gdi::HFONT,
        edit_wndproc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    ) -> Result<Self, WinError> {
        let class_name = WideCString::new(PANE_CLASS_NAME)?;
        let window = OwnedWindow::create(&WindowSpec {
            ex_style: WINDOW_EX_STYLE::default(),
            class_name: &class_name,
            title: WideCStr::empty(),
            style: WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_CLIPCHILDREN | WS_VSCROLL,
            x: rect.left,
            y: rect.top,
            width: (rect.right - rect.left).max(0),
            height: (rect.bottom - rect.top).max(0),
            parent: Some(parent),
            child_id: Some(id),
            create_param: None,
        })?;
        let client = get_client_rect(window.hwnd());
        let client_w = (client.right - client.left).max(0);
        let client_h = (client.bottom - client.top).max(0);

        // Compute `address_edit` from the actual client width (excluding `WS_VSCROLL`), so it
        // never overlaps the right-aligned item-count text on first show.
        let nav = compute_nav_rects_from_metrics(client_w, nav_metrics);
        let edit_rect = nav.address_edit;

        let edit_class = WideCString::new("EDIT")?;
        let init_text = WideCString::from_utf16(&first_tab.path_display)
            .unwrap_or_else(|_| WideCString::new("").unwrap_or_else(|_| unreachable!()));
        let address_edit = OwnedWindow::create(&WindowSpec {
            ex_style: WINDOW_EX_STYLE::default(),
            class_name: &edit_class,
            title: &init_text,
            style: WS_CHILD
                | WS_VISIBLE
                | WS_BORDER
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            x: edit_rect.left,
            y: edit_rect.top,
            width: (edit_rect.right - edit_rect.left).max(0),
            height: (edit_rect.bottom - edit_rect.top).max(0),
            parent: Some(window.hwnd()),
            child_id: Some(id.saturating_add(10_000)),
            create_param: None,
        })?;
        // SAFETY: `address_edit` is freshly created and caller guarantees `edit_font` stays alive.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::SendMessageW(
                address_edit.hwnd(),
                windows::Win32::UI::WindowsAndMessaging::WM_SETFONT,
                Some(WPARAM(edit_font.0 as usize)),
                Some(LPARAM(1)),
            );
        }
        // SAFETY: Caller guarantees `edit_wndproc` is valid for the lifetime of the pane.
        let orig_edit_proc =
            unsafe { subclass_window(address_edit.hwnd(), edit_wndproc, id as isize) };

        Ok(Self {
            id,
            uia: None,
            uia_selection_pending: false,
            uia_invoke: None,
            uia_shape: (0, 0, 0, SortSpec::default()),
            slow_timer: None,
            watch: None,
            cancel: None,
            back_buffer: None,
            rename_edit: None,
            address_edit,
            orig_edit_proc,
            window,
            tabs: PaneTabs::new(first_tab),
            generation: 0,
            delta_seq: 0,
            delta_in_flight: false,
            #[cfg(test)]
            dropped_stale_deltas: 0,
            loading: false,
            refresh_in_background: false,
            pending_watch_names: Vec::new(),
            pending_watch_full_refresh: false,
            slow_connecting: false,
            slow_server_label: None,
            deferred_network: false,
            column_widths: ColumnWidths::default(),
            visible: true,
            type_to_find: TypeToFind::default(),
            active,
            drop_highlight: None,
            last_painted_scroll_y: None,
            #[cfg(test)]
            last_paint_was_blit: false,
            full_repaint: true,
            client_w,
            client_h,
            wheel_accum: 0,
        })
    }

    pub fn hwnd(&self) -> HWND {
        self.window.hwnd()
    }

    pub fn edit_hwnd(&self) -> HWND {
        self.address_edit.hwnd()
    }

    pub fn active_tab(&self) -> &Tab {
        self.tabs.active_tab()
    }

    pub fn active_tab_mut(&mut self) -> &mut Tab {
        self.tabs.active_tab_mut()
    }

    pub fn path(&self) -> &WidePath {
        &self.tabs.active_tab().path
    }

    pub fn listing(&self) -> &Listing {
        &self.tabs.active_tab().listing
    }

    pub fn view(&self) -> &View {
        &self.tabs.active_tab().view
    }

    pub fn selected_row(&self) -> Option<usize> {
        self.tabs.active_tab().selected_row
    }

    pub fn scroll_y(&self) -> i32 {
        self.tabs.active_tab().scroll_y
    }

    /// Cancels any active background load and kills the one-shot slow-network timer.
    pub fn cancel_load(&mut self) {
        if let Some(tok) = self.cancel.take() {
            tok.cancel();
        }
        self.slow_timer = None;
        self.loading = false;
        self.refresh_in_background = false;
        self.slow_connecting = false;
        self.slow_server_label = None;
    }

    /// Hides this pane when layout shrinks: cancels load, drops watch & back buffer, keeps tabs.
    pub fn hide_resources(&mut self) {
        self.cancel_load();
        self.watch = None;
        self.delta_in_flight = false;
        self.delta_seq = self.delta_seq.wrapping_add(1);
        self.pending_watch_names.clear();
        self.pending_watch_full_refresh = false;
        self.back_buffer = None;
        self.visible = false;
        self.last_painted_scroll_y = None;
        self.full_repaint = true;
    }

    /// Resets transient load, watch, delta, and generation state before replacing this pane's
    /// tab set (late session restore, including deferred UNC tabs, or loading a folder set).
    /// Advancing `generation` and `delta_seq` ensures no queued completion or watch event from an
    /// earlier directory can populate the new tab or trigger I/O on a deferred network path.
    pub fn reset_for_tab_replace(&mut self) {
        self.cancel_load();
        self.watch = None;
        self.delta_in_flight = false;
        self.delta_seq = self.delta_seq.wrapping_add(1);
        self.pending_watch_names.clear();
        self.pending_watch_full_refresh = false;
        self.type_to_find.clear();
        self.generation = self.generation.wrapping_add(1);
        self.deferred_network = false;
        self.last_painted_scroll_y = None;
        self.full_repaint = true;
    }

    /// Marks a new serialized delta-stat job as in flight for the current generation and returns
    /// its monotonic `delta_seq` token.
    pub fn begin_delta(&mut self) -> u64 {
        self.delta_seq = self.delta_seq.wrapping_add(1);
        self.delta_in_flight = true;
        self.delta_seq
    }

    /// Attaches a pre-enumeration `Watch` handle if it matches the current generation and visibility.
    pub fn attach_watch(&mut self, generation: u64, watch: Watch) {
        if self.visible && generation == self.generation {
            self.watch = Some(watch);
        }
        // Otherwise `watch` drops immediately, sending `Close(id)` to `qx-watcher`.
    }

    /// Buffers changed filenames observed by the watcher while baseline enumeration is still running.
    pub fn buffer_watch_names(&mut self, names: Vec<Vec<u16>>) {
        if self.pending_watch_full_refresh {
            return;
        }
        for name in names {
            if let Some(existing) = self
                .pending_watch_names
                .iter_mut()
                .find(|existing| equals_ignore_case(existing, &name))
            {
                *existing = name;
                continue;
            }
            if self.pending_watch_names.len() >= WATCH_MAX_DELTA_NAMES {
                self.pending_watch_full_refresh = true;
                self.pending_watch_names.clear();
                return;
            }
            self.pending_watch_names.push(name);
        }
    }

    /// Consumes any buffered mid-enumeration watch changes so they reconcile against the freshly
    /// completed baseline listing.
    pub fn take_pending_watch_reconcile(&mut self) -> Option<PendingWatchReconcile> {
        if self.pending_watch_full_refresh {
            self.pending_watch_full_refresh = false;
            self.pending_watch_names.clear();
            Some(PendingWatchReconcile::FullRefresh)
        } else if !self.pending_watch_names.is_empty() {
            Some(PendingWatchReconcile::Delta(std::mem::take(
                &mut self.pending_watch_names,
            )))
        } else {
            None
        }
    }

    /// Starts a foreground navigation in the active tab, incrementing generation and clearing rows.
    pub fn begin_navigate(&mut self, path: WidePath, record_history: bool) -> u64 {
        self.cancel_load();
        self.watch = None;
        self.delta_in_flight = false;
        self.delta_seq = self.delta_seq.wrapping_add(1);
        self.pending_watch_names.clear();
        self.pending_watch_full_refresh = false;
        self.type_to_find.clear();
        self.generation = self.generation.wrapping_add(1);
        let tab = self.tabs.active_tab_mut();
        if record_history && tab.path != path {
            let old = tab.path.clone();
            tab.history.push(old);
        }
        tab.set_path(path);
        tab.listing = Listing::new();
        tab.view = View::with_spec(tab.view.spec());
        tab.listing_loaded = false;
        tab.error_text = None;
        tab.scroll_y = 0;
        tab.selected_row = None;
        tab.selected_name = None;
        tab.multi_selected.clear();
        tab.selection_anchor = None;
        self.loading = true;
        self.refresh_in_background = false;
        self.deferred_network = false;
        self.last_painted_scroll_y = None;
        self.full_repaint = true;
        self.generation
    }

    /// Starts a non-flickering background refresh of the active tab (keeping existing rows visible
    /// until the fresh listing arrives). Used on tab switch, network activation, F5, and watcher overflow.
    pub fn begin_background_refresh(&mut self) -> u64 {
        self.cancel_load();
        self.watch = None;
        self.delta_in_flight = false;
        self.delta_seq = self.delta_seq.wrapping_add(1);
        self.pending_watch_names.clear();
        self.pending_watch_full_refresh = false;
        self.generation = self.generation.wrapping_add(1);
        self.loading = true;
        self.refresh_in_background = self.tabs.active_tab().listing_loaded;
        self.deferred_network = false;
        self.full_repaint = true;
        self.generation
    }

    /// Arms the one-shot slow-network timer when loading a network path (`0` disables timer).
    pub fn arm_slow_timer(&mut self, path: &WidePath, threshold_ms: u32) {
        self.slow_timer = None;
        self.slow_connecting = false;
        if path.is_network() && threshold_ms > 0 {
            self.slow_server_label = path.network_server_display_utf16();
            if let Ok(guard) = TimerGuard::start(self.hwnd(), SLOW_NET_TIMER_ID, threshold_ms) {
                self.slow_timer = Some(guard);
            }
        } else {
            self.slow_server_label = None;
        }
    }

    /// Invoked on `WM_TIMER(SLOW_NET_TIMER_ID)`: drops the one-shot timer and shows the slow banner.
    pub fn on_slow_timer_fired(&mut self) -> bool {
        // Always drop the timer so idle CPU remains strictly 0.
        self.slow_timer = None;
        if self.loading && !self.slow_connecting {
            self.slow_connecting = true;
            self.full_repaint = true;
            true
        } else {
            false
        }
    }

    /// Produces a deferred sync updating the address bar text to match the active tab.
    pub fn address_text_sync(&self) -> Option<(HWND, WideCString)> {
        let cstr = WideCString::from_utf16(&self.tabs.active_tab().path_display).ok()?;
        Some((self.edit_hwnd(), cstr))
    }

    /// Applies an incremental batch from the I/O pool if `generation` matches.
    pub fn apply_batch(
        &mut self,
        generation: u64,
        chunk: Listing,
        is_first: bool,
        theme: &Theme,
    ) -> Option<ScrollSync> {
        if generation != self.generation {
            return None;
        }
        self.slow_timer = None;
        self.slow_connecting = false;
        let tab = self.tabs.active_tab_mut();
        if is_first {
            tab.listing = chunk;
            tab.view = View::sorted(&tab.listing, tab.view.spec());
            tab.listing_loaded = true;
        } else {
            let old_len = tab.listing.len();
            tab.listing.extend_from_chunk(&chunk);
            tab.view.append(&tab.listing, old_len);
        }
        remap_selection(tab);
        tab.error_text = None;
        self.full_repaint = true;
        Some(self.scroll_sync(theme))
    }

    /// Applies the completion payload from the I/O pool if `generation` matches.
    pub fn apply_complete(
        &mut self,
        generation: u64,
        chunk: Listing,
        was_streamed: bool,
        theme: &Theme,
    ) -> Option<ScrollSync> {
        if generation != self.generation {
            return None;
        }
        let was_bg = self.refresh_in_background;
        self.loading = false;
        self.refresh_in_background = false;
        self.cancel = None;
        self.slow_timer = None;
        self.slow_connecting = false;
        self.slow_server_label = None;

        let tab = self.tabs.active_tab_mut();
        tab.error_text = None;
        tab.listing_loaded = true;
        if was_streamed {
            let old_len = tab.listing.len();
            tab.listing.extend_from_final_chunk(&chunk);
            tab.view.append(&tab.listing, old_len);
        } else {
            tab.listing = chunk;
            tab.view = View::sorted(&tab.listing, tab.view.spec());
            if !was_bg {
                tab.scroll_y = 0;
                self.last_painted_scroll_y = None;
            }
        }
        remap_selection(tab);
        let max_y = self.max_scroll_y(theme);
        self.tabs.active_tab_mut().scroll_y = self.tabs.active_tab().scroll_y.clamp(0, max_y);
        self.full_repaint = true;
        Some(self.scroll_sync(theme))
    }

    /// Applies a watcher-driven delta stat batch if both `generation` and `delta_seq` match the
    /// currently in-flight serialized delta job.
    ///
    /// Returns `(accepted, Option<ScrollSync>)` so the caller can dispatch any buffered follow-up
    /// watch changes once the in-flight delta finishes, even if the batch made no visible row diff.
    pub fn apply_delta(
        &mut self,
        generation: u64,
        delta_seq: u64,
        updates: &[DeltaUpdate],
        theme: &Theme,
    ) -> (bool, Option<ScrollSync>) {
        if generation != self.generation || delta_seq != self.delta_seq {
            #[cfg(test)]
            {
                self.dropped_stale_deltas += 1;
            }
            return (false, None);
        }
        self.delta_in_flight = false;
        let tab = self.tabs.active_tab_mut();
        if !tab.listing.apply_delta(updates) {
            return (true, None);
        }
        tab.view.rebuild(&tab.listing);
        remap_selection(tab);
        let max_y = self.max_scroll_y(theme);
        self.tabs.active_tab_mut().scroll_y = self.tabs.active_tab().scroll_y.clamp(0, max_y);
        self.full_repaint = true;
        (true, Some(self.scroll_sync(theme)))
    }

    /// Applies a load error if `generation` matches.
    pub fn apply_error(&mut self, generation: u64, msg: &str, theme: &Theme) -> Option<ScrollSync> {
        if generation != self.generation {
            return None;
        }
        self.loading = false;
        self.refresh_in_background = false;
        self.cancel = None;
        self.slow_timer = None;
        self.slow_connecting = false;
        self.slow_server_label = None;

        let tab = self.tabs.active_tab_mut();
        tab.listing.clear();
        tab.view.clear();
        tab.listing_loaded = false;
        tab.error_text = Some(msg.encode_utf16().collect());
        tab.scroll_y = 0;
        self.last_painted_scroll_y = None;
        self.full_repaint = true;
        Some(self.scroll_sync(theme))
    }

    /// Handles a `Cancelled` event: ignores superseded generations and clears loading state for
    /// the current generation so a pane never stays stuck on `"Loading..."`.
    pub fn apply_cancelled(&mut self, generation: u64, theme: &Theme) -> Option<ScrollSync> {
        if generation != self.generation {
            return None;
        }
        let was_bg = self.refresh_in_background;
        self.loading = false;
        self.refresh_in_background = false;
        self.cancel = None;
        self.slow_timer = None;
        self.slow_connecting = false;
        self.slow_server_label = None;

        if !was_bg {
            self.tabs.active_tab_mut().error_text = Some(
                "Load cancelled (press F5 to retry)"
                    .encode_utf16()
                    .collect(),
            );
        }
        self.full_repaint = true;
        Some(self.scroll_sync(theme))
    }

    pub fn set_active(&mut self, active: bool) -> bool {
        if self.active != active {
            self.active = active;
            self.full_repaint = true;
            true
        } else {
            false
        }
    }

    pub fn on_resize(&mut self, width: i32, height: i32, theme: &Theme) -> PaneUiSync {
        self.client_w = width.max(0);
        self.client_h = height.max(0);
        let max_y = self.max_scroll_y(theme);
        self.tabs.active_tab_mut().scroll_y = self.tabs.active_tab().scroll_y.clamp(0, max_y);
        self.last_painted_scroll_y = None;
        self.full_repaint = true;
        let nav = compute_nav_rects(self.client_w, theme);
        PaneUiSync {
            scroll: Some(self.scroll_sync(theme)),
            address_rect: Some((self.edit_hwnd(), nav.address_edit)),
            address_text: None,
            invalidate: None,
        }
    }

    pub fn on_dpi_changed(&mut self, theme: &Theme) -> PaneUiSync {
        let max_y = self.max_scroll_y(theme);
        self.tabs.active_tab_mut().scroll_y = self.tabs.active_tab().scroll_y.clamp(0, max_y);
        self.last_painted_scroll_y = None;
        self.full_repaint = true;
        let nav = compute_nav_rects(self.client_w, theme);
        PaneUiSync {
            scroll: Some(self.scroll_sync(theme)),
            address_rect: Some((self.edit_hwnd(), nav.address_edit)),
            address_text: None,
            invalidate: Some(self.hwnd()),
        }
    }

    #[inline]
    pub fn list_height(&self, theme: &Theme) -> i32 {
        (self.client_h - theme.header_height).max(0)
    }

    #[inline]
    pub fn total_content_height(&self, theme: &Theme) -> i32 {
        let rows = i64::try_from(self.view().len()).unwrap_or(i64::MAX);
        let px = rows.saturating_mul(theme.row_height as i64);
        i32::try_from(px).unwrap_or(i32::MAX - 1)
    }

    #[inline]
    pub fn max_scroll_y(&self, theme: &Theme) -> i32 {
        (self.total_content_height(theme) - self.list_height(theme)).max(0)
    }

    pub fn scroll_sync(&self, theme: &Theme) -> ScrollSync {
        let total = self.total_content_height(theme);
        let page = self.list_height(theme).max(1) as u32;
        let max_range = (total - 1).max(0);
        ScrollSync {
            hwnd: self.hwnd(),
            max_range,
            page,
            pos: self.scroll_y(),
        }
    }

    pub fn set_scroll_y(&mut self, new_y: i32, theme: &Theme) -> Option<ScrollSync> {
        let clamped = new_y.clamp(0, self.max_scroll_y(theme));
        if clamped == self.scroll_y() {
            return None;
        }
        self.tabs.active_tab_mut().scroll_y = clamped;
        Some(self.scroll_sync(theme))
    }

    pub fn on_wheel(&mut self, delta: i16, theme: &Theme) -> Option<ScrollSync> {
        self.wheel_accum += delta as i32;
        let step_px = (self.wheel_accum * SCROLL_ROWS_PER_NOTCH * theme.row_height) / WHEEL_DELTA;
        if step_px == 0 {
            return None;
        }
        self.wheel_accum -=
            (step_px * WHEEL_DELTA) / (SCROLL_ROWS_PER_NOTCH * theme.row_height).max(1);
        self.set_scroll_y(self.scroll_y() - step_px, theme)
    }

    /// Computes tab strip rectangles: `(tab_rect, optional_close_rect)` per tab plus `+` button rect.
    pub fn tab_layout(&self, theme: &Theme) -> (Vec<(RECT, Option<RECT>)>, RECT) {
        let count = self.tabs.len().max(1);
        let h = theme.tab_bar_height;
        let avail = (self.client_w - theme.tab_new_w - 4).max(0);
        let per_tab =
            (avail / count as i32).clamp(theme.tab_min_w.min(avail.max(1)), theme.tab_max_w);
        let show_close = count > 1 && per_tab >= theme.tab_close_w + 24;

        let mut rects = Vec::with_capacity(count);
        let mut x = 2;
        for _ in 0..count {
            let right = (x + per_tab).min(avail + 2);
            let tab_rc = RECT {
                left: x,
                top: 2,
                right,
                bottom: h,
            };
            let close_rc = if show_close {
                Some(RECT {
                    left: (right - theme.tab_close_w - 3).max(x),
                    top: 4,
                    right: right - 3,
                    bottom: h - 3,
                })
            } else {
                None
            };
            rects.push((tab_rc, close_rc));
            x = right + 1;
        }
        let new_btn = RECT {
            left: (x + 2).min(self.client_w),
            top: 3,
            right: (x + 2 + theme.tab_new_w).min(self.client_w),
            bottom: h - 2,
        };
        (rects, new_btn)
    }

    /// Computes the `[ Cancel ]` button rectangle when `self.slow_connecting` is true.
    pub fn cancel_btn_rect(&self, theme: &Theme) -> Option<RECT> {
        if !self.slow_connecting {
            return None;
        }
        let top = theme.header_height + theme.pad_x + theme.row_height + theme.pad_x;
        let btn_w = qx_win::user::scale_for_dpi(84, theme.dpi);
        let btn_h = qx_win::user::scale_for_dpi(26, theme.dpi);
        Some(RECT {
            left: theme.pad_x,
            top,
            right: (theme.pad_x + btn_w)
                .min(self.client_w - theme.pad_x)
                .max(theme.pad_x),
            bottom: (top + btn_h).min(self.client_h),
        })
    }

    /// Computes the `[ Load ]` button rectangle when a restored network path is deferred at startup.
    pub fn load_deferred_btn_rect(&self, theme: &Theme) -> Option<RECT> {
        if !self.deferred_network {
            return None;
        }
        let top = theme.header_height + theme.pad_x + theme.row_height + theme.pad_x;
        let btn_w = qx_win::user::scale_for_dpi(84, theme.dpi);
        let btn_h = qx_win::user::scale_for_dpi(26, theme.dpi);
        Some(RECT {
            left: theme.pad_x,
            top,
            right: (theme.pad_x + btn_w)
                .min(self.client_w - theme.pad_x)
                .max(theme.pad_x),
            bottom: (top + btn_h).min(self.client_h),
        })
    }

    /// Computes this pane's column layout using its own `column_widths` scaled to `theme.dpi`.
    pub fn column_layout(&self, theme: &Theme) -> [ColumnRect; 4] {
        column_layout_with_widths(self.client_w, theme, self.column_widths)
    }

    /// Updates a column's 96-DPI logical width from a header divider drag at client coordinate `x`.
    pub fn drag_column_divider(&mut self, column: SortColumn, x: i32, theme: &Theme) -> bool {
        let cols = self.column_layout(theme);
        let col_rect = match column {
            SortColumn::Size => cols[1],
            SortColumn::Modified => cols[2],
            SortColumn::Type => cols[3],
            SortColumn::Name => return false,
        };
        let px = (col_rect.right - x).max(1);
        let dpi = theme.dpi.max(96);
        let logical = ((px as i64 * 96 + (dpi as i64 / 2)) / dpi as i64)
            .clamp(i64::from(MIN_COL_WIDTH), i64::from(MAX_COL_WIDTH)) as u16;
        let old = self.column_widths;
        match column {
            SortColumn::Size => self.column_widths.size = logical,
            SortColumn::Modified => self.column_widths.modified = logical,
            SortColumn::Type => self.column_widths.kind = logical,
            SortColumn::Name => return false,
        }
        if self.column_widths != old {
            self.full_repaint = true;
            true
        } else {
            false
        }
    }

    /// Resets `column` (or all columns) back to default widths.
    pub fn reset_column_width(&mut self, column: SortColumn) -> bool {
        let def = ColumnWidths::default();
        let old = self.column_widths;
        match column {
            SortColumn::Size => self.column_widths.size = def.size,
            SortColumn::Modified => self.column_widths.modified = def.modified,
            SortColumn::Type => self.column_widths.kind = def.kind,
            SortColumn::Name => self.column_widths = def,
        }
        if self.column_widths != old {
            self.full_repaint = true;
            true
        } else {
            false
        }
    }

    /// Hit-tests `(x, y)` against tabs, nav buttons, cancel/load buttons, column headers/dividers, and file rows.
    pub fn hit_test(&self, x: i32, y: i32, theme: &Theme) -> PaneHit {
        if y < theme.tab_bar_height {
            let (tabs, new_btn) = self.tab_layout(theme);
            for (idx, &(tab_rc, close_rc)) in tabs.iter().enumerate() {
                if let Some(c_rc) = close_rc
                    && rect_contains(c_rc, x, y)
                {
                    return PaneHit::CloseTab(idx);
                }
                if rect_contains(tab_rc, x, y) {
                    return PaneHit::Tab(idx);
                }
            }
            if rect_contains(new_btn, x, y) {
                return PaneHit::NewTab;
            }
            return PaneHit::Empty;
        }

        if y < theme.nav_bottom {
            let nav = compute_nav_rects(self.client_w, theme);
            if rect_contains(nav.back, x, y) {
                return PaneHit::Back;
            }
            if rect_contains(nav.forward, x, y) {
                return PaneHit::Forward;
            }
            if rect_contains(nav.up, x, y) {
                return PaneHit::Up;
            }
            return PaneHit::Empty;
        }

        if y < theme.header_height {
            let cols = self.column_layout(theme);
            let grab = qx_win::user::scale_for_dpi(4, theme.dpi).max(3);
            for col in &cols[1..] {
                if (x - col.hit_left).abs() <= grab {
                    return PaneHit::ColumnDivider(col.column);
                }
            }
            return cols
                .iter()
                .find(|c| x >= c.hit_left && x < c.hit_right)
                .map_or(PaneHit::Empty, |c| PaneHit::Column(c.column));
        }

        if let Some(cancel_rc) = self.cancel_btn_rect(theme)
            && rect_contains(cancel_rc, x, y)
        {
            return PaneHit::CancelSlow;
        }

        if let Some(load_rc) = self.load_deferred_btn_rect(theme)
            && rect_contains(load_rc, x, y)
        {
            return PaneHit::LoadDeferred;
        }

        if let Some(row) = self.hit_test_row(y, theme) {
            PaneHit::Row(row)
        } else {
            PaneHit::Empty
        }
    }

    /// Maps a client-area y coordinate to a row index if it falls on an existing item.
    pub fn hit_test_row(&self, y: i32, theme: &Theme) -> Option<usize> {
        if y < theme.header_height
            || self.view().is_empty()
            || self.slow_connecting
            || self.deferred_network
        {
            return None;
        }
        let rel = (y - theme.header_height) as i64 + self.scroll_y() as i64;
        if rel < 0 {
            return None;
        }
        let row = (rel / theme.row_height as i64) as usize;
        if row < self.view().len() {
            Some(row)
        } else {
            None
        }
    }

    /// Selects `row` (recording its name for refresh remapping) and scrolls it into view.
    pub fn select_row(&mut self, row: Option<usize>, theme: &Theme) -> Option<ScrollSync> {
        let len = self.view().len();
        let clamped = row.filter(|&r| r < len);
        let sync = self.scroll_row_into_view(clamped, theme);
        self.uia_selection_pending |= clamped.is_some();
        let tab = self.tabs.active_tab_mut();
        tab.selected_row = clamped;
        tab.multi_selected.clear();
        tab.selection_anchor = clamped;
        tab.selected_name = clamped.and_then(|r| {
            let idx = tab.view.entry_index(r)?;
            let entry = tab.listing.get(idx)?;
            Some(tab.listing.name_utf16(entry).to_vec())
        });
        self.full_repaint = true;
        sync
    }

    fn scroll_row_into_view(&mut self, row: Option<usize>, theme: &Theme) -> Option<ScrollSync> {
        let r = row?;
        let row_top = (r as i64 * theme.row_height as i64).min(i32::MAX as i64) as i32;
        let row_bottom = row_top.saturating_add(theme.row_height);
        let list_h = self.list_height(theme);
        let cur_y = self.scroll_y();
        if row_top < cur_y {
            self.set_scroll_y(row_top, theme)
        } else if list_h > 0 && row_bottom > cur_y + list_h {
            self.set_scroll_y(row_bottom - list_h, theme)
        } else {
            None
        }
    }

    /// Ctrl+Click: toggles `row` inside the current multi-selection.
    pub fn toggle_row_selection(&mut self, row: usize, theme: &Theme) -> Option<ScrollSync> {
        if row >= self.view().len() {
            return None;
        }
        let sync = self.scroll_row_into_view(Some(row), theme);
        let tab = self.tabs.active_tab_mut();
        if tab.multi_selected.is_empty()
            && let Some(prev) = tab.selected_row
        {
            tab.multi_selected.push(prev);
        }
        match tab.multi_selected.binary_search(&row) {
            Ok(pos) => {
                tab.multi_selected.remove(pos);
            }
            Err(pos) => {
                tab.multi_selected.insert(pos, row);
            }
        }
        if tab.multi_selected.len() <= 1 {
            let only = tab.multi_selected.pop();
            tab.selected_row = only;
            tab.selection_anchor = only;
        } else {
            tab.selected_row = Some(row);
            tab.selection_anchor = Some(row);
        }
        tab.selected_name = tab.selected_row.and_then(|r| {
            let idx = tab.view.entry_index(r)?;
            let entry = tab.listing.get(idx)?;
            Some(tab.listing.name_utf16(entry).to_vec())
        });
        self.uia_selection_pending |= tab.selected_row.is_some();
        self.full_repaint = true;
        sync
    }

    /// Shift+Click / Shift+Arrow: selects the contiguous range from anchor to `row`.
    pub fn extend_selection_to(&mut self, row: usize, theme: &Theme) -> Option<ScrollSync> {
        let len = self.view().len();
        if row >= len {
            return None;
        }
        let sync = self.scroll_row_into_view(Some(row), theme);
        let tab = self.tabs.active_tab_mut();
        let anchor = tab.selection_anchor.or(tab.selected_row).unwrap_or(row);
        tab.selection_anchor = Some(anchor);
        tab.selected_row = Some(row);
        tab.multi_selected.clear();
        let (lo, hi) = if anchor <= row {
            (anchor, row)
        } else {
            (row, anchor)
        };
        if lo < hi {
            tab.multi_selected.extend(lo..=hi);
        }
        tab.selected_name = tab.view.entry_index(row).and_then(|idx| {
            let entry = tab.listing.get(idx)?;
            Some(tab.listing.name_utf16(entry).to_vec())
        });
        self.uia_selection_pending = true;
        self.full_repaint = true;
        sync
    }

    /// Ctrl+A: selects every row in the active tab.
    pub fn select_all(&mut self) {
        let len = self.view().len();
        if len == 0 {
            return;
        }
        let tab = self.tabs.active_tab_mut();
        tab.multi_selected.clear();
        if len > 1 {
            tab.multi_selected.extend(0..len);
        }
        if tab.selected_row.is_none() {
            tab.selected_row = Some(0);
        }
        tab.selection_anchor = Some(0);
        tab.selected_name = tab.selected_row.and_then(|r| {
            let idx = tab.view.entry_index(r)?;
            let entry = tab.listing.get(idx)?;
            Some(tab.listing.name_utf16(entry).to_vec())
        });
        self.uia_selection_pending = true;
        self.full_repaint = true;
    }

    /// Returns the UTF-16 filenames of all currently selected rows in display order.
    pub fn selected_entry_names(&self) -> Vec<Vec<u16>> {
        let tab = self.tabs.active_tab();
        let mut out = Vec::new();
        if !tab.multi_selected.is_empty() {
            for &r in &tab.multi_selected {
                if let Some(idx) = tab.view.entry_index(r)
                    && let Some(entry) = tab.listing.get(idx)
                {
                    let name = tab.listing.name_utf16(entry);
                    if !name.is_empty() {
                        out.push(name.to_vec());
                    }
                }
            }
        } else if let Some(r) = tab.selected_row
            && let Some(idx) = tab.view.entry_index(r)
            && let Some(entry) = tab.listing.get(idx)
        {
            let name = tab.listing.name_utf16(entry);
            if !name.is_empty() {
                out.push(name.to_vec());
            }
        }
        out
    }

    /// Returns `(row, name_utf16, is_dir)` for the primary selected item (for inline rename).
    pub fn selected_single_entry(&self) -> Option<(usize, Vec<u16>, bool)> {
        let tab = self.tabs.active_tab();
        let r = tab.selected_row?;
        let idx = tab.view.entry_index(r)?;
        let entry = tab.listing.get(idx)?;
        let name = tab.listing.name_utf16(entry);
        if name.is_empty() {
            return None;
        }
        Some((r, name.to_vec(), entry.is_dir()))
    }

    /// Returns every entry's UTF-16 name in the active tab (used to pick unique "New folder").
    pub fn all_entry_names(&self) -> Vec<Vec<u16>> {
        let tab = self.tabs.active_tab();
        let mut names = Vec::with_capacity(tab.listing.len());
        for i in 0..tab.listing.len() {
            if let Some(e) = tab.listing.get(i) {
                names.push(tab.listing.name_utf16(e).to_vec());
            }
        }
        names
    }

    /// Computes the client-coordinate rectangle covering `row`'s Name column text for inline rename.
    pub fn rename_edit_rect(&self, row: usize, theme: &Theme) -> Option<RECT> {
        let y =
            theme.header_height + (row as i32).saturating_mul(theme.row_height) - self.scroll_y();
        if y + theme.row_height <= theme.header_height || y >= self.client_h {
            return None;
        }
        let [name_col, ..] = self.column_layout(theme);
        let left = name_col.left + theme.icon_size + theme.pad_x / 2;
        let right = name_col
            .right
            .max(left + qx_win::user::scale_for_dpi(120, theme.dpi))
            .min(self.client_w - 2);
        Some(RECT {
            left,
            top: y.max(theme.header_height),
            right: right.max(left + 20),
            bottom: (y + theme.row_height).min(self.client_h),
        })
    }

    /// Sets drag-and-drop visual highlight and returns `true` if the visual state changed.
    pub fn set_drop_highlight(&mut self, highlight: Option<Option<usize>>) -> bool {
        if self.drop_highlight != highlight {
            self.drop_highlight = highlight;
            self.full_repaint = true;
            true
        } else {
            false
        }
    }

    /// Takes the inline-rename `EDIT` handle out so the caller can drop it outside `APP` borrow.
    pub fn take_rename_edit(&mut self) -> Option<InlineRename> {
        self.rename_edit.take()
    }

    /// Returns the subfolder `WidePath` if `row` points to a valid directory entry.
    pub fn subfolder_path_for_row(&self, row: usize) -> Option<WidePath> {
        let tab = self.tabs.active_tab();
        let idx = tab.view.entry_index(row)?;
        let entry = tab.listing.get(idx)?;
        if !entry.is_dir() {
            return None;
        }
        let name = tab.listing.name_utf16(entry);
        if name.is_empty() {
            return None;
        }
        Some(tab.path.join_child(name))
    }

    /// UIA events owed after a paint: `(root, rows changed, newly selected row)`. Only when a
    /// UIA client has asked for this pane's provider; otherwise nothing is tracked.
    pub fn take_uia_events(&mut self) -> Option<(qx_win::uia::UiaRootRef, bool, Option<usize>)> {
        let root = self.uia.as_ref()?.handle();
        let tab = self.tabs.active_tab();
        let shape = (tab.id, self.generation, tab.view.len(), tab.view.spec());
        let changed = shape != self.uia_shape;
        self.uia_shape = shape;
        let selected = if std::mem::take(&mut self.uia_selection_pending) {
            tab.selected_row
        } else {
            None
        };
        Some((root, changed, selected))
    }

    pub fn sort_spec(&self) -> SortSpec {
        self.view().spec()
    }

    /// Header click / sort shortcut: sorts by `column` (same column flips direction), keeping the
    /// selected entry selected and in view.
    pub fn sort_by(&mut self, column: SortColumn, theme: &Theme) -> Option<ScrollSync> {
        let tab = self.tabs.active_tab_mut();
        let selected_entry = tab.selected_row.and_then(|r| tab.view.entry_index(r));
        let spec = tab.view.spec().clicked(column);
        tab.view.set_sort(&tab.listing, spec);
        let row = selected_entry.and_then(|i| tab.view.row_of_entry(i));
        self.full_repaint = true;
        self.select_row(row, theme)
    }

    /// Renders this pane via its GDI back buffer, using blit scrolling when only `scroll_y` changed,
    /// for a paint the caller began (`BeginPaint` sends messages, so it runs before `APP` is
    /// borrowed). Returns `Some` when system-image-list icons remain: the caller must call
    /// `PendingPaint::finish` after releasing `APP`, then hand the buffer back.
    #[must_use]
    pub fn paint(
        &mut self,
        paint_dc: PaintDc,
        theme: &Theme,
        icons: &mut IconCache,
    ) -> Option<PendingPaint> {
        let hwnd = self.hwnd();
        let w = self.client_w;
        let h = self.client_h;
        if w <= 0 || h <= 0 {
            return None;
        }

        let resized = match &mut self.back_buffer {
            Some(bb) => bb.resize(Some(hwnd), w, h).unwrap_or(false),
            None => match BackBuffer::new(Some(hwnd), w, h) {
                Ok(bb) => {
                    self.back_buffer = Some(bb);
                    true
                }
                Err(_) => return None,
            },
        };
        if resized {
            self.full_repaint = true;
            self.last_painted_scroll_y = None;
        }

        let bb = self.back_buffer.as_ref()?;
        let mut deferred = DeferredIcons::new();
        let mut clip = RECT::default();
        let dc = bb.dc();
        let list_top = theme.header_height.min(h);
        let list_h = (h - list_top).max(0);
        let scroll_y = self.scroll_y();
        let tab = self.tabs.active_tab();

        let delta = self.last_painted_scroll_y.map(|prev| scroll_y - prev);
        let can_blit_scroll = !self.full_repaint
            && !self.slow_connecting
            && !self.deferred_network
            && tab.error_text.is_none()
            && !tab.view.is_empty()
            && list_h > 0
            && matches!(delta, Some(d) if d != 0 && d.abs() < list_h);

        if can_blit_scroll && let Some(d) = delta {
            let strip = if d > 0 {
                dc.bit_blt_self(0, list_top, w, list_h - d, 0, list_top + d);
                RECT {
                    left: 0,
                    top: h - d,
                    right: w,
                    bottom: h,
                }
            } else {
                let up = -d;
                dc.bit_blt_self(0, list_top + up, w, list_h - up, 0, list_top);
                RECT {
                    left: 0,
                    top: list_top,
                    right: w,
                    bottom: list_top + up,
                }
            };
            self.paint_rows_in_strip(dc, theme, list_top, strip, icons, &mut deferred);
            clip = strip;
            #[cfg(test)]
            {
                self.last_paint_was_blit = true;
            }
        } else {
            self.paint_tab_bar(dc, theme, w);
            self.paint_nav_bar(dc, theme, w);
            self.paint_column_header(dc, theme, w);
            let list_rect = RECT {
                left: 0,
                top: list_top,
                right: w,
                bottom: h,
            };
            if self.slow_connecting
                || self.deferred_network
                || tab.error_text.is_some()
                || tab.view.is_empty()
            {
                self.paint_status_body(dc, theme, list_rect);
            } else {
                self.paint_rows_in_strip(dc, theme, list_top, list_rect, icons, &mut deferred);
                clip = list_rect;
            }
            if self.drop_highlight == Some(None) && list_rect.bottom > list_rect.top + 4 {
                // Deferred icons are drawn later: keep them inside this border.
                clip = RECT {
                    left: clip.left + 1,
                    top: clip.top + 1,
                    right: clip.right - 1,
                    bottom: clip.bottom - 1,
                };
                let _p = dc.select(&theme.active_border_pen);
                dc.draw_line(
                    list_rect.left,
                    list_rect.top,
                    list_rect.right,
                    list_rect.top,
                );
                dc.draw_line(
                    list_rect.left,
                    list_rect.bottom - 1,
                    list_rect.right,
                    list_rect.bottom - 1,
                );
                dc.draw_line(
                    list_rect.left,
                    list_rect.top,
                    list_rect.left,
                    list_rect.bottom,
                );
                dc.draw_line(
                    list_rect.right - 1,
                    list_rect.top,
                    list_rect.right - 1,
                    list_rect.bottom,
                );
            }
            #[cfg(test)]
            {
                self.last_paint_was_blit = false;
            }
        }

        self.last_painted_scroll_y = Some(scroll_y);
        self.full_repaint = false;

        if deferred.is_empty() {
            paint_dc.present_from(dc, w, h);
            return None;
        }
        Some(PendingPaint {
            paint_dc,
            back_buffer: self.back_buffer.take()?,
            clip,
            icons: deferred,
            w,
            h,
        })
    }

    /// Hands back the buffer from `PendingPaint::finish`. Returns `false` (dropping it) when a
    /// paint nested inside `finish` already made a newer one: the caller should repaint.
    pub fn restore_back_buffer(&mut self, bb: BackBuffer) -> bool {
        if self.back_buffer.is_some() {
            return false;
        }
        self.back_buffer = Some(bb);
        true
    }

    fn paint_tab_bar(&self, dc: &MemDc, theme: &Theme, w: i32) {
        let h = theme.tab_bar_height;
        let strip_rc = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        let strip_bg = if self.active {
            &theme.active_header_bg_brush
        } else {
            &theme.tab_strip_brush
        };
        dc.fill_rect(strip_rc, strip_bg);

        let (rects, new_btn) = self.tab_layout(theme);
        let active_idx = self.tabs.active_index();
        let text_y = ((h - qx_win::user::scale_for_dpi(14, theme.dpi)) / 2).max(2);

        for (idx, (tab, &(tab_rc, close_rc))) in
            self.tabs.tabs().iter().zip(rects.iter()).enumerate()
        {
            let is_cur = idx == active_idx;
            dc.fill_rect(
                tab_rc,
                if is_cur {
                    &theme.tab_active_brush
                } else {
                    &theme.header_bg_brush
                },
            );

            // Top accent line on active tab of active pane; subtle border around tabs.
            {
                let pen = if is_cur && self.active {
                    &theme.active_border_pen
                } else {
                    &theme.border_pen
                };
                let _p = dc.select(pen);
                dc.draw_line(tab_rc.left, tab_rc.top, tab_rc.right, tab_rc.top);
                if is_cur && self.active {
                    dc.draw_line(tab_rc.left, tab_rc.top + 1, tab_rc.right, tab_rc.top + 1);
                }
            }
            {
                let _p = dc.select(&theme.border_pen);
                dc.draw_line(tab_rc.left, tab_rc.top, tab_rc.left, tab_rc.bottom);
                dc.draw_line(
                    tab_rc.right - 1,
                    tab_rc.top,
                    tab_rc.right - 1,
                    tab_rc.bottom,
                );
            }

            let _font = dc.select(if is_cur {
                &theme.header_font
            } else {
                &theme.font
            });
            dc.set_text_color(if is_cur {
                theme.header_text_color
            } else {
                theme.muted_text_color
            });
            let text_right = close_rc.map_or(tab_rc.right - 4, |c| c.left - 2);
            let text_clip = RECT {
                left: tab_rc.left + 6,
                top: tab_rc.top,
                right: text_right.max(tab_rc.left + 6),
                bottom: tab_rc.bottom,
            };
            dc.draw_text_utf16(text_clip.left, text_y, text_clip, &tab.title);

            if let Some(c_rc) = close_rc {
                let _f = dc.select(&theme.font);
                dc.set_text_color(theme.muted_text_color);
                let x_ch = [b'x' as u16];
                let x_off = c_rc.left + ((c_rc.right - c_rc.left) / 2 - 3).max(0);
                dc.draw_text_utf16(x_off, text_y, c_rc, &x_ch);
            }
        }

        // `+` new tab button.
        if new_btn.right > new_btn.left {
            let _f = dc.select(&theme.header_font);
            dc.set_text_color(theme.header_text_color);
            let plus = [b'+' as u16];
            let px = new_btn.left + ((new_btn.right - new_btn.left) / 2 - 4).max(0);
            dc.draw_text_utf16(px, text_y, new_btn, &plus);
        }

        let _pen = dc.select(&theme.border_pen);
        dc.draw_line(0, h - 1, w, h - 1);
    }

    fn paint_nav_bar(&self, dc: &MemDc, theme: &Theme, w: i32) {
        let top = theme.tab_bar_height;
        let bottom = theme.nav_bottom;
        let rc = RECT {
            left: 0,
            top,
            right: w,
            bottom,
        };
        let bg = if self.active {
            &theme.active_header_bg_brush
        } else {
            &theme.header_bg_brush
        };
        dc.fill_rect(rc, bg);

        let nav = compute_nav_rects(w, theme);
        let tab = self.tabs.active_tab();
        let text_y =
            top + ((theme.nav_bar_height - qx_win::user::scale_for_dpi(14, theme.dpi)) / 2).max(2);

        let _font = dc.select(&theme.header_font);
        let draw_nav_btn = |btn_rc: RECT, glyph: u16, enabled: bool| {
            dc.fill_rect(btn_rc, &theme.btn_bg_brush);
            dc.set_text_color(if enabled {
                theme.header_text_color
            } else {
                theme.disabled_text_color
            });
            let gx = btn_rc.left + ((btn_rc.right - btn_rc.left) / 2 - 4).max(0);
            dc.draw_text_utf16(gx, text_y, btn_rc, &[glyph]);
        };

        draw_nav_btn(nav.back, b'<' as u16, tab.history.can_go_back());
        draw_nav_btn(nav.forward, b'>' as u16, tab.history.can_go_forward());
        draw_nav_btn(nav.up, b'^' as u16, tab.path.parent().is_some());

        // Right-aligned status text (item count or Loading...).
        let mut status_buf = [0u16; 32];
        let status_len = if self.loading {
            copy_ascii_utf16(b"Loading...", &mut status_buf)
        } else {
            fmt_count_utf16(tab.view.len(), &mut status_buf)
        };
        let _f = dc.select(&theme.font);
        dc.set_text_color(theme.muted_text_color);
        dc.draw_text_utf16(
            nav.status.left,
            text_y,
            nav.status,
            &status_buf[..status_len],
        );

        let pen = if self.active {
            &theme.active_border_pen
        } else {
            &theme.border_pen
        };
        let _pen = dc.select(pen);
        dc.draw_line(0, bottom - 1, w, bottom - 1);
    }

    fn paint_status_body(&self, dc: &MemDc, theme: &Theme, list_rect: RECT) {
        dc.fill_rect(list_rect, &theme.bg_brush);
        let _font = dc.select(&theme.font);
        let text_rc = RECT {
            left: list_rect.left + theme.pad_x,
            top: list_rect.top + theme.pad_x,
            right: (list_rect.right - theme.pad_x).max(list_rect.left),
            bottom: list_rect.bottom,
        };
        let tab = self.tabs.active_tab();

        if self.slow_connecting {
            let mut msg = Vec::with_capacity(64);
            msg.extend("Connecting to ".encode_utf16());
            if let Some(ref srv) = self.slow_server_label {
                msg.extend_from_slice(srv);
            } else {
                msg.extend_from_slice(&tab.path_display);
            }
            msg.extend("...".encode_utf16());
            dc.set_text_color(theme.header_text_color);
            dc.draw_text_utf16(text_rc.left, text_rc.top, text_rc, &msg);

            if let Some(btn_rc) = self.cancel_btn_rect(theme) {
                dc.fill_rect(btn_rc, &theme.btn_bg_brush);
                let _p = dc.select(&theme.active_border_pen);
                dc.draw_line(btn_rc.left, btn_rc.top, btn_rc.right, btn_rc.top);
                dc.draw_line(
                    btn_rc.left,
                    btn_rc.bottom - 1,
                    btn_rc.right,
                    btn_rc.bottom - 1,
                );
                dc.draw_line(btn_rc.left, btn_rc.top, btn_rc.left, btn_rc.bottom);
                dc.draw_line(
                    btn_rc.right - 1,
                    btn_rc.top,
                    btn_rc.right - 1,
                    btn_rc.bottom,
                );
                let mut cancel_buf = [0u16; 16];
                let n = copy_ascii_utf16(b"Cancel", &mut cancel_buf);
                let cx = btn_rc.left + ((btn_rc.right - btn_rc.left - 38) / 2).max(4);
                let cy = btn_rc.top + ((btn_rc.bottom - btn_rc.top - 14) / 2).max(2);
                dc.set_text_color(theme.header_text_color);
                dc.draw_text_utf16(cx, cy, btn_rc, &cancel_buf[..n]);
            }
        } else if self.deferred_network {
            let mut msg = Vec::with_capacity(96);
            msg.extend("Network folder not loaded at startup: ".encode_utf16());
            msg.extend_from_slice(&tab.path_display);
            dc.set_text_color(theme.muted_text_color);
            dc.draw_text_utf16(text_rc.left, text_rc.top, text_rc, &msg);

            if let Some(btn_rc) = self.load_deferred_btn_rect(theme) {
                dc.fill_rect(btn_rc, &theme.btn_bg_brush);
                let _p = dc.select(&theme.active_border_pen);
                dc.draw_line(btn_rc.left, btn_rc.top, btn_rc.right, btn_rc.top);
                dc.draw_line(
                    btn_rc.left,
                    btn_rc.bottom - 1,
                    btn_rc.right,
                    btn_rc.bottom - 1,
                );
                dc.draw_line(btn_rc.left, btn_rc.top, btn_rc.left, btn_rc.bottom);
                dc.draw_line(
                    btn_rc.right - 1,
                    btn_rc.top,
                    btn_rc.right - 1,
                    btn_rc.bottom,
                );
                let mut load_buf = [0u16; 16];
                let n = copy_ascii_utf16(b"Load", &mut load_buf);
                let cx = btn_rc.left + ((btn_rc.right - btn_rc.left - 30) / 2).max(4);
                let cy = btn_rc.top + ((btn_rc.bottom - btn_rc.top - 14) / 2).max(2);
                dc.set_text_color(theme.header_text_color);
                dc.draw_text_utf16(cx, cy, btn_rc, &load_buf[..n]);
            }
        } else if let Some(ref err) = tab.error_text {
            dc.set_text_color(theme.error_text_color);
            dc.draw_text_utf16(text_rc.left, text_rc.top, text_rc, err);
        } else if self.loading {
            let mut buf = [0u16; 16];
            let n = copy_ascii_utf16(b"Loading...", &mut buf);
            dc.set_text_color(theme.muted_text_color);
            dc.draw_text_utf16(text_rc.left, text_rc.top, text_rc, &buf[..n]);
        } else {
            let mut buf = [0u16; 20];
            let n = copy_ascii_utf16(b"(Empty folder)", &mut buf);
            dc.set_text_color(theme.muted_text_color);
            dc.draw_text_utf16(text_rc.left, text_rc.top, text_rc, &buf[..n]);
        }
    }

    fn paint_column_header(&self, dc: &MemDc, theme: &Theme, w: i32) {
        let rc = RECT {
            left: 0,
            top: theme.nav_bottom,
            right: w,
            bottom: theme.header_height,
        };
        dc.fill_rect(rc, &theme.header_bg_brush);
        let _font = dc.select(&theme.font);
        let _pen = dc.select(&theme.border_pen);
        let spec = self.sort_spec();
        let text_y = rc.top + ((theme.col_header_height - theme.icon_size) / 2).max(1);
        for col in self.column_layout(theme) {
            let mut buf = [0u16; 24];
            let mut n = copy_ascii_utf16(column_label(col.column).as_bytes(), &mut buf);
            if spec.column == col.column && n + 2 <= buf.len() {
                buf[n] = u16::from(b' ');
                buf[n + 1] = if spec.descending { 0x25BC } else { 0x25B2 }; // ▼ / ▲
                n += 2;
            }
            dc.set_text_color(if spec.column == col.column {
                theme.header_text_color
            } else {
                theme.muted_text_color
            });
            let clip = RECT {
                left: col.left,
                top: rc.top,
                right: col.hit_right.max(col.left),
                bottom: rc.bottom,
            };
            dc.draw_text_utf16(col.left, text_y, clip, &buf[..n]);
            if col.hit_left > 0 {
                dc.draw_line(col.hit_left, rc.top + 4, col.hit_left, rc.bottom - 4);
            }
        }
        dc.draw_line(0, rc.bottom - 1, w, rc.bottom - 1);
    }

    /// Virtualized row renderer: draws ONLY rows intersecting `strip`.
    fn paint_rows_in_strip(
        &self,
        dc: &MemDc,
        theme: &Theme,
        list_top: i32,
        strip: RECT,
        icons: &mut IconCache,
        deferred: &mut DeferredIcons,
    ) {
        if strip.right <= strip.left || strip.bottom <= strip.top {
            return;
        }
        let _saved = dc.save();
        dc.intersect_clip_rect(strip);
        dc.fill_rect(strip, &theme.bg_brush);

        let tab = self.tabs.active_tab();
        let row_h = theme.row_height;
        let row_count = tab.view.len();
        if row_count == 0 {
            return;
        }

        let scroll_y = tab.scroll_y;
        let first_px = (scroll_y + (strip.top - list_top)).max(0);
        let last_px = (scroll_y + (strip.bottom - list_top) - 1).max(0);
        let first_row = (first_px / row_h) as usize;
        let last_row = ((last_px / row_h) as usize + 1).min(row_count);

        let w = self.client_w;
        let [name_col, size_col, date_col, type_col] = self.column_layout(theme);
        let name_left = name_col.left + theme.icon_size + theme.pad_x / 2;
        let mut full_path: Vec<u16> = Vec::new();

        let _font = dc.select(&theme.font);
        let mut size_buf = [0u16; 32];
        let mut date_buf = [0u16; 24];
        let mut type_buf = [0u16; 40];

        for row in first_row..last_row {
            let Some(entry_idx) = tab.view.entry_index(row) else {
                continue;
            };
            let Some(entry) = tab.listing.get(entry_idx) else {
                continue;
            };

            let y = list_top + (row as i32) * row_h - scroll_y;
            let row_rc = RECT {
                left: 0,
                top: y.max(strip.top),
                right: w,
                bottom: (y + row_h).min(strip.bottom),
            };
            if row_rc.bottom <= row_rc.top {
                continue;
            }

            if tab.is_row_selected(row) {
                dc.fill_rect(row_rc, &theme.sel_brush);
            } else if self.drop_highlight == Some(Some(row)) {
                dc.fill_rect(row_rc, &theme.active_header_bg_brush);
            } else if (row & 1) == 1 {
                dc.fill_rect(row_rc, &theme.alt_row_brush);
            }
            if self.drop_highlight == Some(Some(row)) {
                let _p = dc.select(&theme.active_border_pen);
                dc.draw_line(row_rc.left, row_rc.top, row_rc.right, row_rc.top);
                dc.draw_line(
                    row_rc.left,
                    row_rc.bottom - 1,
                    row_rc.right,
                    row_rc.bottom - 1,
                );
            }

            let text_y = y + theme.text_top_pad;
            let is_dir = entry.is_dir();
            let name = tab.listing.name_utf16(entry);

            let path_arg = per_file_icon_path(tab, name, entry.attrs, &mut full_path);
            let icon_y = y + (row_h - theme.icon_size) / 2;
            match icons.row_icon(name, entry.attrs, path_arg) {
                RowIcon::System(list, index) => deferred.push((list, index, name_col.left, icon_y)),
                RowIcon::File(icon) => icon.draw(dc, name_col.left, icon_y, theme.icon_size),
                RowIcon::None => {}
            }

            dc.set_text_color(if is_dir {
                theme.dir_text_color
            } else {
                theme.text_color
            });
            let name_clip = RECT {
                left: name_left,
                top: row_rc.top,
                right: name_col.right.max(name_left),
                bottom: row_rc.bottom,
            };
            dc.draw_text_utf16(name_left, text_y, name_clip, name);

            dc.set_text_color(theme.muted_text_color);
            if size_col.right > size_col.left + 16 && !is_dir {
                let n = fmt_size_utf16(entry.size, false, &mut size_buf);
                let tw = dc.measure_text_width(&size_buf[..n]);
                let size_clip = RECT {
                    left: size_col.left,
                    top: row_rc.top,
                    right: size_col.right,
                    bottom: row_rc.bottom,
                };
                dc.draw_text_utf16(
                    (size_col.right - tw).max(size_col.left),
                    text_y,
                    size_clip,
                    &size_buf[..n],
                );
            }

            if date_col.right > date_col.left + 32 {
                let n = fmt_mtime_utf16(entry.mtime, &mut date_buf);
                if n > 0 {
                    let date_clip = RECT {
                        left: date_col.left,
                        top: row_rc.top,
                        right: date_col.right,
                        bottom: row_rc.bottom,
                    };
                    dc.draw_text_utf16(date_col.left, text_y, date_clip, &date_buf[..n]);
                }
            }

            if type_col.right > type_col.left + 16 {
                let type_clip = RECT {
                    left: type_col.left,
                    top: row_rc.top,
                    right: type_col.right,
                    bottom: row_rc.bottom,
                };
                match icons.type_name(name, is_dir) {
                    Some(t) if !t.is_empty() => {
                        dc.draw_text_utf16(type_col.left, text_y, type_clip, t);
                    }
                    _ => {
                        let n = fallback_type_utf16(name, is_dir, &mut type_buf);
                        dc.draw_text_utf16(type_col.left, text_y, type_clip, &type_buf[..n]);
                    }
                }
            }
        }
    }
}

/// One column's pixel extent: text spans `left..right`, clicks hit `hit_left..hit_right`.
#[derive(Debug, Clone, Copy)]
pub struct ColumnRect {
    pub column: SortColumn,
    pub left: i32,
    pub right: i32,
    pub hit_left: i32,
    pub hit_right: i32,
}

/// Column order and widths using per-pane logical 96-DPI column widths scaled to `theme.dpi`.
pub fn column_layout_with_widths(
    client_w: i32,
    theme: &Theme,
    widths: ColumnWidths,
) -> [ColumnRect; 4] {
    let w = widths.clamped();
    let col_size_w = qx_win::user::scale_for_dpi(i32::from(w.size), theme.dpi);
    let col_date_w = qx_win::user::scale_for_dpi(i32::from(w.modified), theme.dpi);
    let col_type_w = qx_win::user::scale_for_dpi(i32::from(w.kind), theme.dpi);
    let pad = theme.pad_x;
    let type_right = (client_w - pad).max(0);
    let type_left = (type_right - col_type_w).max(0);
    let date_right = (type_left - pad).max(0);
    let date_left = (date_right - col_date_w).max(0);
    let size_right = (date_left - pad * 2).max(0);
    let size_left = (size_right - col_size_w).max(0);
    let name_left = pad;
    let name_right = (size_left - pad).max(name_left);
    let half = pad / 2;
    [
        ColumnRect {
            column: SortColumn::Name,
            left: name_left,
            right: name_right,
            hit_left: 0,
            hit_right: size_left - half,
        },
        ColumnRect {
            column: SortColumn::Size,
            left: size_left,
            right: size_right,
            hit_left: size_left - half,
            hit_right: date_left - half,
        },
        ColumnRect {
            column: SortColumn::Modified,
            left: date_left,
            right: date_right,
            hit_left: date_left - half,
            hit_right: type_left - half,
        },
        ColumnRect {
            column: SortColumn::Type,
            left: type_left,
            right: type_right,
            hit_left: type_left - half,
            hit_right: client_w,
        },
    ]
}

pub fn column_label(column: SortColumn) -> &'static str {
    match column {
        SortColumn::Name => "Name",
        SortColumn::Size => "Size",
        SortColumn::Modified => "Modified",
        SortColumn::Type => "Type",
    }
}

/// Type text shown until the shell answers: "File folder", "XLSX File" or "File".
pub fn fallback_type_utf16(name: &[u16], is_dir: bool, dst: &mut [u16]) -> usize {
    if is_dir {
        return copy_ascii_utf16(b"File folder", dst);
    }
    let ext = qx_core::listing::extension(name);
    let mut pos = 0;
    for &c in ext.iter().take(dst.len().saturating_sub(6)) {
        dst[pos] = if (u16::from(b'a')..=u16::from(b'z')).contains(&c) {
            c - 32
        } else {
            c
        };
        pos += 1;
    }
    if pos > 0 {
        pos += copy_ascii_utf16(b" File", &mut dst[pos..]);
        pos
    } else {
        copy_ascii_utf16(b"File", dst)
    }
}

/// Formats a size the way the Size column shows it (for UI Automation too).
pub fn size_text(size: u64) -> Vec<u16> {
    let mut buf = [0u16; 32];
    let n = fmt_size_utf16(size, false, &mut buf);
    buf[..n].to_vec()
}

/// Formats a modification time the way the Modified column shows it.
pub fn mtime_text(mtime: i64) -> Vec<u16> {
    let mut buf = [0u16; 24];
    let n = fmt_mtime_utf16(mtime, &mut buf);
    buf[..n].to_vec()
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.cancel_load();
        self.watch = None;
        self.back_buffer = None;
        if let Some(orig) = self.orig_edit_proc.take() {
            // SAFETY: Restores the original EDIT WNDPROC before `address_edit` drops so Win32's
            // EDIT control runs its own `WM_DESTROY` / `WM_NCDESTROY` cleanup cleanly.
            unsafe {
                qx_win::user::restore_wndproc(self.address_edit.hwnd(), orig);
            }
        }
    }
}

pub fn compute_nav_rects(client_w: i32, theme: &Theme) -> NavBarRects {
    compute_nav_rects_from_metrics(client_w, NavBarMetrics::from_theme(theme))
}

pub fn compute_nav_rects_from_metrics(client_w: i32, metrics: NavBarMetrics) -> NavBarRects {
    let top = metrics.tab_bar_height + 3;
    let bottom = (metrics.nav_bottom - 4).max(top + 1);
    let bw = metrics.nav_btn_w;
    let gap = 2;

    let back = RECT {
        left: 4,
        top,
        right: 4 + bw,
        bottom,
    };
    let forward = RECT {
        left: back.right + gap,
        top,
        right: back.right + gap + bw,
        bottom,
    };
    let up = RECT {
        left: forward.right + gap,
        top,
        right: forward.right + gap + bw,
        bottom,
    };

    let status_w = qx_win::user::scale_for_dpi(88, metrics.dpi).min((client_w / 4).max(0));
    let status = RECT {
        left: (client_w - status_w - 4).max(up.right + 4),
        top,
        right: (client_w - 4).max(0),
        bottom,
    };
    let address_edit = RECT {
        left: up.right + 4,
        top,
        right: (status.left - 4).max(up.right + 4),
        bottom,
    };

    NavBarRects {
        back,
        forward,
        up,
        address_edit,
        status,
    }
}

/// Full path for a per-file icon lookup, or `None` to use the type icon. Per-file icons only for
/// folders the I/O worker confirmed are on a local volume (§3.1), never when unknown, and the
/// path is built from that verified final path: a link retargeted later cannot redirect it.
pub(crate) fn per_file_icon_path<'a>(
    tab: &Tab,
    name: &[u16],
    attrs: u32,
    buf: &'a mut Vec<u16>,
) -> Option<&'a [u16]> {
    let dir = tab.listing.local_dir.as_deref()?;
    crate::icons::per_file_icon_allowed(name, attrs).then_some(())?;
    buf.clear();
    buf.extend_from_slice(dir);
    if buf.last() != Some(&u16::from(b'\\')) {
        buf.push(u16::from(b'\\'));
    }
    buf.extend_from_slice(name);
    // Shell form only if dropping `\\?\` keeps the meaning of the whole path; else type icon.
    let buf: &'a Vec<u16> = buf;
    qx_core::path::plain_drive_path(buf)
}

fn remap_selection(tab: &mut Tab) {
    tab.multi_selected.clear();
    if let Some(ref name) = tab.selected_name {
        tab.selected_row = tab
            .listing
            .find_index_by_name(name)
            .and_then(|idx| tab.view.row_of_entry(idx));
    } else if let Some(r) = tab.selected_row
        && r >= tab.view.len()
    {
        tab.selected_row = None;
    }
    tab.selection_anchor = tab.selected_row;
}

fn copy_ascii_utf16(src: &[u8], dst: &mut [u16]) -> usize {
    let n = src.len().min(dst.len());
    for (d, &b) in dst.iter_mut().zip(src.iter()).take(n) {
        *d = b as u16;
    }
    n
}

fn push_u64_utf16(mut val: u64, dst: &mut [u16], pos: &mut usize) {
    let mut digits = [0u16; 20];
    let mut n = 0usize;
    if val == 0 {
        digits[0] = b'0' as u16;
        n = 1;
    } else {
        while val > 0 {
            digits[n] = b'0' as u16 + (val % 10) as u16;
            val /= 10;
            n += 1;
        }
    }
    for i in (0..n).rev() {
        if *pos < dst.len() {
            dst[*pos] = digits[i];
            *pos += 1;
        }
    }
}

fn fmt_count_utf16(count: usize, dst: &mut [u16; 32]) -> usize {
    let mut pos = 0;
    push_u64_utf16(count as u64, dst, &mut pos);
    let suffix: &[u8] = if count == 1 { b" item" } else { b" items" };
    pos += copy_ascii_utf16(suffix, &mut dst[pos..]);
    pos
}

fn fmt_size_utf16(size: u64, is_dir: bool, dst: &mut [u16; 32]) -> usize {
    if is_dir {
        return copy_ascii_utf16(b"<DIR>", dst);
    }
    let mut pos = 0;
    if size < 1024 {
        push_u64_utf16(size, dst, &mut pos);
        pos += copy_ascii_utf16(b" B", &mut dst[pos..]);
    } else if size < 1024 * 1024 {
        push_u64_utf16((size + 511) / 1024, dst, &mut pos);
        pos += copy_ascii_utf16(b" KB", &mut dst[pos..]);
    } else if size < 1024 * 1024 * 1024 {
        let mb10 = (size * 10) / (1024 * 1024);
        push_u64_utf16(mb10 / 10, dst, &mut pos);
        if pos < dst.len() {
            dst[pos] = b'.' as u16;
            pos += 1;
        }
        push_u64_utf16(mb10 % 10, dst, &mut pos);
        pos += copy_ascii_utf16(b" MB", &mut dst[pos..]);
    } else {
        let gb10 = (size * 10) / (1024 * 1024 * 1024);
        push_u64_utf16(gb10 / 10, dst, &mut pos);
        if pos < dst.len() {
            dst[pos] = b'.' as u16;
            pos += 1;
        }
        push_u64_utf16(gb10 % 10, dst, &mut pos);
        pos += copy_ascii_utf16(b" GB", &mut dst[pos..]);
    }
    pos
}

fn push_2digits(val: u16, dst: &mut [u16], pos: &mut usize) {
    if *pos + 2 <= dst.len() {
        dst[*pos] = b'0' as u16 + (val / 10) % 10;
        dst[*pos + 1] = b'0' as u16 + (val % 10);
        *pos += 2;
    }
}

fn fmt_mtime_utf16(mtime: i64, dst: &mut [u16; 24]) -> usize {
    let Some(dt) = filetime_to_local_parts(mtime) else {
        return 0;
    };
    let mut pos = 0;
    push_u64_utf16(dt.year as u64, dst, &mut pos);
    if pos < dst.len() {
        dst[pos] = b'-' as u16;
        pos += 1;
    }
    push_2digits(dt.month, dst, &mut pos);
    if pos < dst.len() {
        dst[pos] = b'-' as u16;
        pos += 1;
    }
    push_2digits(dt.day, dst, &mut pos);
    if pos < dst.len() {
        dst[pos] = b' ' as u16;
        pos += 1;
    }
    push_2digits(dt.hour, dst, &mut pos);
    if pos < dst.len() {
        dst[pos] = b':' as u16;
        pos += 1;
    }
    push_2digits(dt.minute, dst, &mut pos);
    pos
}

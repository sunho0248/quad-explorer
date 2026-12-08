//! Custom-drawn, virtualized GDI file list pane with blit scrolling (docs/architecture.md §1).
//!
//! Each pane owns its child `OwnedWindow` (`WS_CHILD | WS_VISIBLE | WS_VSCROLL`), its own GDI
//! `BackBuffer`, and its current `Listing` + `View`. Scrolling blits the untouched pixels inside
//! the back buffer and repaints only the newly exposed strip.

use qx_core::{CancelToken, Listing, View, WidePath};
use qx_win::fs::filetime_to_local_parts;
use qx_win::user::{WindowSpec, get_client_rect, set_vscroll_info};
use qx_win::{BackBuffer, MemDc, OwnedWindow, PaintDc, WideCStr, WideCString, WinError};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    WINDOW_EX_STYLE, WS_CHILD, WS_CLIPSIBLINGS, WS_VISIBLE, WS_VSCROLL,
};

use crate::theme::Theme;

/// Window class name for custom virtualized list panes.
pub const PANE_CLASS_NAME: &str = "QxListPane";

const WHEEL_DELTA: i32 = 120;
const SCROLL_ROWS_PER_NOTCH: i32 = 3;

/// Scrollbar state snapshot returned by `Pane` mutations so `SetScrollInfo` is always invoked
/// OUTSIDE any `RefCell` borrow (prevents `WM_SIZE` re-entrancy when Windows shows/hides the bar).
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

/// One folder pane inside the main window.
pub struct Pane {
    pub id: usize,
    pub window: OwnedWindow,
    pub back_buffer: Option<BackBuffer>,
    pub path: WidePath,
    pub path_display: Vec<u16>,
    pub listing: Listing,
    pub view: View,
    pub generation: u64,
    pub cancel: Option<CancelToken>,
    pub loading: bool,
    pub error_text: Option<Vec<u16>>,
    pub scroll_y: i32,
    pub last_painted_scroll_y: Option<i32>,
    #[cfg(test)]
    pub last_paint_was_blit: bool,
    pub full_repaint: bool,
    pub selected_row: Option<usize>,
    pub active: bool,
    pub client_w: i32,
    pub client_h: i32,
    pub wheel_accum: i32,
}

impl Pane {
    /// Creates a new child pane window attached to `parent` and initially bound to `path`.
    pub fn create(
        id: usize,
        parent: HWND,
        rect: RECT,
        path: WidePath,
        active: bool,
    ) -> Result<Self, WinError> {
        let class_name = WideCString::new(PANE_CLASS_NAME)?;
        let window = OwnedWindow::create(&WindowSpec {
            ex_style: WINDOW_EX_STYLE::default(),
            class_name: &class_name,
            title: WideCStr::empty(),
            style: WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_VSCROLL,
            x: rect.left,
            y: rect.top,
            width: (rect.right - rect.left).max(0),
            height: (rect.bottom - rect.top).max(0),
            parent: Some(parent),
            child_id: Some(id),
            create_param: None,
        })?;
        let client = get_client_rect(window.hwnd());
        let path_display = path.display_utf16();

        Ok(Self {
            id,
            window,
            back_buffer: None,
            path,
            path_display,
            listing: Listing::new(),
            view: View::default(),
            generation: 0,
            cancel: None,
            loading: false,
            error_text: None,
            scroll_y: 0,
            last_painted_scroll_y: None,
            #[cfg(test)]
            last_paint_was_blit: false,
            full_repaint: true,
            selected_row: None,
            active,
            client_w: client.right - client.left,
            client_h: client.bottom - client.top,
            wheel_accum: 0,
        })
    }

    pub fn hwnd(&self) -> HWND {
        self.window.hwnd()
    }

    /// Cancels any active background load for this pane.
    pub fn cancel_load(&mut self) {
        if let Some(tok) = self.cancel.take() {
            tok.cancel();
        }
        self.loading = false;
    }

    /// Prepares this pane for a new folder navigation, incrementing its generation.
    pub fn begin_navigate(&mut self, path: WidePath) -> u64 {
        self.cancel_load();
        self.generation = self.generation.wrapping_add(1);
        self.path = path;
        self.path_display = self.path.display_utf16();
        self.listing.clear();
        self.view.clear();
        self.error_text = None;
        self.loading = true;
        self.scroll_y = 0;
        self.last_painted_scroll_y = None;
        self.selected_row = None;
        self.full_repaint = true;
        self.generation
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
        if is_first {
            self.listing = chunk;
            self.view = View::identity(self.listing.len());
        } else {
            let old_len = self.listing.len();
            self.listing.extend_from_chunk(&chunk);
            self.view.extend_identity(old_len, self.listing.len());
        }
        self.error_text = None;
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
        self.loading = false;
        self.cancel = None;
        self.error_text = None;
        if was_streamed {
            let old_len = self.listing.len();
            self.listing.extend_from_chunk(&chunk);
            self.view.extend_identity(old_len, self.listing.len());
        } else {
            self.listing = chunk;
            self.view = View::identity(self.listing.len());
            self.scroll_y = 0;
            self.last_painted_scroll_y = None;
        }
        self.full_repaint = true;
        Some(self.scroll_sync(theme))
    }

    /// Applies a load error if `generation` matches.
    pub fn apply_error(&mut self, generation: u64, msg: &str, theme: &Theme) -> Option<ScrollSync> {
        if generation != self.generation {
            return None;
        }
        self.loading = false;
        self.cancel = None;
        self.listing.clear();
        self.view.clear();
        self.error_text = Some(msg.encode_utf16().collect());
        self.scroll_y = 0;
        self.last_painted_scroll_y = None;
        self.full_repaint = true;
        Some(self.scroll_sync(theme))
    }

    /// Handles a `Cancelled` event for this pane: ignores superseded generations, and clears
    /// the loading state for the current generation so a pane can never get stuck on "Loading...".
    pub fn apply_cancelled(&mut self, generation: u64, theme: &Theme) -> Option<ScrollSync> {
        if generation != self.generation {
            return None;
        }
        self.loading = false;
        self.cancel = None;
        self.error_text = Some(
            "Load cancelled (press F5 to retry)"
                .encode_utf16()
                .collect(),
        );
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

    pub fn on_resize(&mut self, width: i32, height: i32, theme: &Theme) -> ScrollSync {
        self.client_w = width.max(0);
        self.client_h = height.max(0);
        self.scroll_y = self.scroll_y.clamp(0, self.max_scroll_y(theme));
        self.last_painted_scroll_y = None;
        self.full_repaint = true;
        self.scroll_sync(theme)
    }

    pub fn on_dpi_changed(&mut self, theme: &Theme) -> ScrollSync {
        self.scroll_y = self.scroll_y.clamp(0, self.max_scroll_y(theme));
        self.last_painted_scroll_y = None;
        self.full_repaint = true;
        self.scroll_sync(theme)
    }

    #[inline]
    pub fn list_height(&self, theme: &Theme) -> i32 {
        (self.client_h - theme.header_height).max(0)
    }

    #[inline]
    pub fn total_content_height(&self, theme: &Theme) -> i32 {
        let rows = i64::try_from(self.view.len()).unwrap_or(i64::MAX);
        let px = rows.saturating_mul(theme.row_height as i64);
        i32::try_from(px).unwrap_or(i32::MAX - 1)
    }

    #[inline]
    pub fn max_scroll_y(&self, theme: &Theme) -> i32 {
        (self.total_content_height(theme) - self.list_height(theme)).max(0)
    }

    /// Computes Win32 vertical scrollbar parameters without calling into Win32 yet.
    pub fn scroll_sync(&self, theme: &Theme) -> ScrollSync {
        let total = self.total_content_height(theme);
        let page = self.list_height(theme).max(1) as u32;
        let max_range = (total - 1).max(0);
        ScrollSync {
            hwnd: self.hwnd(),
            max_range,
            page,
            pos: self.scroll_y,
        }
    }

    /// Sets vertical scroll offset (clamped) and returns scrollbar update if it changed.
    pub fn set_scroll_y(&mut self, new_y: i32, theme: &Theme) -> Option<ScrollSync> {
        let clamped = new_y.clamp(0, self.max_scroll_y(theme));
        if clamped == self.scroll_y {
            return None;
        }
        self.scroll_y = clamped;
        Some(self.scroll_sync(theme))
    }

    /// Handles a mouse wheel delta (supports smooth precision scrolling).
    pub fn on_wheel(&mut self, delta: i16, theme: &Theme) -> Option<ScrollSync> {
        self.wheel_accum += delta as i32;
        let step_px = (self.wheel_accum * SCROLL_ROWS_PER_NOTCH * theme.row_height) / WHEEL_DELTA;
        if step_px == 0 {
            return None;
        }
        self.wheel_accum -=
            (step_px * WHEEL_DELTA) / (SCROLL_ROWS_PER_NOTCH * theme.row_height).max(1);
        self.set_scroll_y(self.scroll_y - step_px, theme)
    }

    /// Maps a client-area y coordinate to a row index if it falls on an existing item.
    pub fn hit_test_row(&self, y: i32, theme: &Theme) -> Option<usize> {
        if y < theme.header_height || self.view.is_empty() {
            return None;
        }
        let rel = (y - theme.header_height) as i64 + self.scroll_y as i64;
        if rel < 0 {
            return None;
        }
        let row = (rel / theme.row_height as i64) as usize;
        if row < self.view.len() {
            Some(row)
        } else {
            None
        }
    }

    /// Selects `row` and ensures it is visible within the viewport.
    pub fn select_row(&mut self, row: Option<usize>, theme: &Theme) -> Option<ScrollSync> {
        let clamped = row.filter(|&r| r < self.view.len());
        let mut sync = None;
        if let Some(r) = clamped {
            let row_top = (r as i64 * theme.row_height as i64).min(i32::MAX as i64) as i32;
            let row_bottom = row_top.saturating_add(theme.row_height);
            let list_h = self.list_height(theme);
            if row_top < self.scroll_y {
                sync = self.set_scroll_y(row_top, theme);
            } else if list_h > 0 && row_bottom > self.scroll_y + list_h {
                sync = self.set_scroll_y(row_bottom - list_h, theme);
            }
        }
        self.selected_row = clamped;
        self.full_repaint = true;
        sync
    }

    /// Returns the subfolder `WidePath` if `row` points to a valid directory entry.
    pub fn subfolder_path_for_row(&self, row: usize) -> Option<WidePath> {
        let idx = self.view.entry_index(row)?;
        let entry = self.listing.get(idx)?;
        if !entry.is_dir() {
            return None;
        }
        let name = self.listing.name_utf16(entry);
        if name.is_empty() {
            return None;
        }
        Some(self.path.join_child(name))
    }

    /// Renders this pane via its GDI back buffer, using blit scrolling when only `scroll_y` changed.
    pub fn paint(&mut self, theme: &Theme) {
        let hwnd = self.hwnd();
        let Ok(paint_dc) = PaintDc::begin(hwnd) else {
            return;
        };
        let w = self.client_w;
        let h = self.client_h;
        if w <= 0 || h <= 0 {
            return;
        }

        // Ensure back buffer matches current client dimensions.
        let resized = match &mut self.back_buffer {
            Some(bb) => bb.resize(Some(hwnd), w, h).unwrap_or(false),
            None => match BackBuffer::new(Some(hwnd), w, h) {
                Ok(bb) => {
                    self.back_buffer = Some(bb);
                    true
                }
                Err(_) => return,
            },
        };
        if resized {
            self.full_repaint = true;
            self.last_painted_scroll_y = None;
        }

        let Some(bb) = self.back_buffer.as_ref() else {
            return;
        };
        let dc = bb.dc();
        let list_top = theme.header_height.min(h);
        let list_h = (h - list_top).max(0);

        let delta = self.last_painted_scroll_y.map(|prev| self.scroll_y - prev);
        let can_blit_scroll = !self.full_repaint
            && self.error_text.is_none()
            && !self.view.is_empty()
            && list_h > 0
            && matches!(delta, Some(d) if d != 0 && d.abs() < list_h);

        if can_blit_scroll && let Some(d) = delta {
            let strip = if d > 0 {
                // Scrolling down: shift existing list pixels up and paint newly exposed bottom strip.
                dc.bit_blt_self(0, list_top, w, list_h - d, 0, list_top + d);
                RECT {
                    left: 0,
                    top: h - d,
                    right: w,
                    bottom: h,
                }
            } else {
                // Scrolling up: shift existing list pixels down and paint newly exposed top strip.
                let up = -d;
                dc.bit_blt_self(0, list_top + up, w, list_h - up, 0, list_top);
                RECT {
                    left: 0,
                    top: list_top,
                    right: w,
                    bottom: list_top + up,
                }
            };
            self.paint_rows_in_strip(dc, theme, list_top, strip);
            #[cfg(test)]
            {
                self.last_paint_was_blit = true;
            }
        } else {
            self.paint_header(dc, theme, w, list_top);
            let list_rect = RECT {
                left: 0,
                top: list_top,
                right: w,
                bottom: h,
            };
            if self.error_text.is_some() || self.view.is_empty() {
                self.paint_status_body(dc, theme, list_rect);
            } else {
                self.paint_rows_in_strip(dc, theme, list_top, list_rect);
            }
            #[cfg(test)]
            {
                self.last_paint_was_blit = false;
            }
        }

        self.last_painted_scroll_y = Some(self.scroll_y);
        self.full_repaint = false;

        paint_dc.present_from(dc, w, h);
    }

    fn paint_header(&self, dc: &MemDc, theme: &Theme, w: i32, header_h: i32) {
        let rc = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: header_h,
        };
        let bg = if self.active {
            &theme.active_header_bg_brush
        } else {
            &theme.header_bg_brush
        };
        dc.fill_rect(rc, bg);

        let _font = dc.select(&theme.header_font);
        dc.set_text_color(theme.header_text_color);

        // Build compact right-aligned status text on the stack (item count or Loading).
        let mut status_buf = [0u16; 32];
        let status_len = if self.loading {
            copy_ascii_utf16(b"Loading...", &mut status_buf)
        } else {
            fmt_count_utf16(self.view.len(), &mut status_buf)
        };
        let status_w = qx_win::user::scale_for_dpi(88, theme.dpi).min(w / 3);
        let path_rc = RECT {
            left: theme.pad_x,
            top: 0,
            right: (w - status_w - theme.pad_x).max(theme.pad_x),
            bottom: header_h - 1,
        };
        let text_y = ((header_h - qx_win::user::scale_for_dpi(16, theme.dpi)) / 2).max(2);
        dc.draw_text_utf16(path_rc.left, text_y, path_rc, &self.path_display);

        let status_rc = RECT {
            left: (w - status_w).max(0),
            top: 0,
            right: (w - theme.pad_x).max(0),
            bottom: header_h - 1,
        };
        dc.set_text_color(theme.muted_text_color);
        dc.draw_text_utf16(status_rc.left, text_y, status_rc, &status_buf[..status_len]);

        let pen = if self.active {
            &theme.active_border_pen
        } else {
            &theme.border_pen
        };
        let _pen = dc.select(pen);
        dc.draw_line(0, header_h - 1, w, header_h - 1);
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
        if let Some(ref err) = self.error_text {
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

    /// Virtualized row renderer: draws ONLY rows intersecting `strip` (zero heap allocations).
    fn paint_rows_in_strip(&self, dc: &MemDc, theme: &Theme, list_top: i32, strip: RECT) {
        if strip.right <= strip.left || strip.bottom <= strip.top {
            return;
        }
        // `SaveDC` + `IntersectClipRect` creates ZERO GDI objects per paint.
        let _saved = dc.save();
        dc.intersect_clip_rect(strip);
        dc.fill_rect(strip, &theme.bg_brush);

        let row_h = theme.row_height;
        let row_count = self.view.len();
        if row_count == 0 {
            return;
        }

        let first_px = (self.scroll_y + (strip.top - list_top)).max(0);
        let last_px = (self.scroll_y + (strip.bottom - list_top) - 1).max(0);
        let first_row = (first_px / row_h) as usize;
        let last_row = ((last_px / row_h) as usize + 1).min(row_count);

        let w = self.client_w;
        let date_right = (w - theme.pad_x).max(0);
        let date_left = (date_right - theme.col_date_w).max(0);
        let size_right = (date_left - theme.pad_x).max(0);
        let size_left = (size_right - theme.col_size_w).max(0);
        let name_left = theme.pad_x;
        let name_right = (size_left - theme.pad_x).max(name_left);

        let _font = dc.select(&theme.font);
        let mut size_buf = [0u16; 32];
        let mut date_buf = [0u16; 24];

        for row in first_row..last_row {
            let Some(entry_idx) = self.view.entry_index(row) else {
                continue;
            };
            let Some(entry) = self.listing.get(entry_idx) else {
                continue;
            };

            let y = list_top + (row as i32) * row_h - self.scroll_y;
            let row_rc = RECT {
                left: 0,
                top: y.max(strip.top),
                right: w,
                bottom: (y + row_h).min(strip.bottom),
            };
            if row_rc.bottom <= row_rc.top {
                continue;
            }

            if self.selected_row == Some(row) {
                dc.fill_rect(row_rc, &theme.sel_brush);
            } else if (row & 1) == 1 {
                dc.fill_rect(row_rc, &theme.alt_row_brush);
            }

            let text_y = y + theme.text_top_pad;
            let is_dir = entry.is_dir();

            // Column 0: UTF-16 name straight from Listing's arena (no UTF-8 conversion).
            dc.set_text_color(if is_dir {
                theme.dir_text_color
            } else {
                theme.text_color
            });
            let name_clip = RECT {
                left: name_left,
                top: row_rc.top,
                right: name_right,
                bottom: row_rc.bottom,
            };
            let name = self.listing.name_utf16(entry);
            dc.draw_text_utf16(name_left, text_y, name_clip, name);

            // Column 1: Size or `<DIR>`.
            if size_right > size_left + 16 {
                dc.set_text_color(theme.muted_text_color);
                let n = fmt_size_utf16(entry.size, is_dir, &mut size_buf);
                let size_clip = RECT {
                    left: size_left,
                    top: row_rc.top,
                    right: size_right,
                    bottom: row_rc.bottom,
                };
                dc.draw_text_utf16(size_left, text_y, size_clip, &size_buf[..n]);
            }

            // Column 2: Modified timestamp `YYYY-MM-DD HH:MM`.
            if date_right > date_left + 32 {
                let n = fmt_mtime_utf16(entry.mtime, &mut date_buf);
                if n > 0 {
                    dc.set_text_color(theme.muted_text_color);
                    let date_clip = RECT {
                        left: date_left,
                        top: row_rc.top,
                        right: date_right,
                        bottom: row_rc.bottom,
                    };
                    dc.draw_text_utf16(date_left, text_y, date_clip, &date_buf[..n]);
                }
            }
        }
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.cancel_load();
        // Drop back buffer before `OwnedWindow` so GDI resources release cleanly before HWND goes.
        self.back_buffer = None;
    }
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

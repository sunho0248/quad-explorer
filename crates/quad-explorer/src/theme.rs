//! Per-DPI GDI resources (fonts, brushes, pens, scaled metrics).
//!
//! All GDI objects live in `Theme` and are rebuilt only on `WM_DPICHANGED`; nothing is
//! allocated per paint (docs/architecture.md §4.5).

#![deny(unsafe_code)]

use qx_win::gdi::rgb;
use qx_win::user::scale_for_dpi;
use qx_win::{Brush, Font, Pen, WideCString, WinError};

/// Owns all GDI drawing resources for a given DPI. Dropping replaces/frees every handle cleanly.
pub struct Theme {
    pub dpi: u32,
    pub font: Font,
    pub header_font: Font,
    pub bg_brush: Brush,
    pub alt_row_brush: Brush,
    pub sel_brush: Brush,
    pub header_bg_brush: Brush,
    pub active_header_bg_brush: Brush,
    pub tab_strip_brush: Brush,
    pub tab_active_brush: Brush,
    pub btn_bg_brush: Brush,
    pub splitter_brush: Brush,
    pub splitter_active_brush: Brush,
    pub border_pen: Pen,
    pub active_border_pen: Pen,

    pub text_color: u32,
    pub dir_text_color: u32,
    pub muted_text_color: u32,
    pub disabled_text_color: u32,
    pub error_text_color: u32,
    pub header_text_color: u32,

    pub row_height: i32,
    pub tab_bar_height: i32,
    pub nav_bar_height: i32,
    /// Bottom of the navigation strip (tab bar + address bar).
    pub nav_bottom: i32,
    pub col_header_height: i32,
    /// Top of the list rows: tab bar + address bar + column header.
    pub header_height: i32,
    pub nav_btn_w: i32,
    pub tab_min_w: i32,
    pub tab_max_w: i32,
    pub tab_close_w: i32,
    pub tab_new_w: i32,
    pub splitter_px: i32,
    pub pad_x: i32,
    pub text_top_pad: i32,
    pub col_size_w: i32,
    pub col_date_w: i32,
    pub col_type_w: i32,
    pub icon_size: i32,
}

impl Theme {
    pub fn for_dpi(dpi: u32) -> Result<Self, WinError> {
        let face = WideCString::new("Segoe UI")?;
        let font_px = scale_for_dpi(13, dpi);
        let header_font_px = scale_for_dpi(13, dpi);
        let tab_bar_height = scale_for_dpi(26, dpi).max(20);
        let nav_bar_height = scale_for_dpi(28, dpi).max(22);
        let col_header_height = scale_for_dpi(24, dpi).max(18);

        Ok(Self {
            dpi,
            font: Font::create_ui(font_px, 400, &face)?,
            header_font: Font::create_ui(header_font_px, 600, &face)?,
            bg_brush: Brush::solid(rgb(255, 255, 255))?,
            alt_row_brush: Brush::solid(rgb(249, 250, 252))?,
            sel_brush: Brush::solid(rgb(204, 229, 247))?,
            header_bg_brush: Brush::solid(rgb(242, 244, 247))?,
            active_header_bg_brush: Brush::solid(rgb(228, 238, 250))?,
            tab_strip_brush: Brush::solid(rgb(230, 234, 240))?,
            tab_active_brush: Brush::solid(rgb(255, 255, 255))?,
            btn_bg_brush: Brush::solid(rgb(236, 240, 246))?,
            splitter_brush: Brush::solid(rgb(218, 222, 228))?,
            splitter_active_brush: Brush::solid(rgb(138, 166, 200))?,
            border_pen: Pen::solid(1, rgb(206, 212, 220))?,
            active_border_pen: Pen::solid(1, rgb(64, 130, 212))?,

            text_color: rgb(28, 30, 34),
            dir_text_color: rgb(16, 78, 152),
            muted_text_color: rgb(104, 112, 122),
            disabled_text_color: rgb(176, 182, 190),
            error_text_color: rgb(184, 34, 34),
            header_text_color: rgb(32, 36, 42),

            row_height: scale_for_dpi(22, dpi).max(16),
            tab_bar_height,
            nav_bar_height,
            nav_bottom: tab_bar_height + nav_bar_height,
            col_header_height,
            header_height: tab_bar_height + nav_bar_height + col_header_height,
            nav_btn_w: scale_for_dpi(24, dpi).max(20),
            tab_min_w: scale_for_dpi(64, dpi),
            tab_max_w: scale_for_dpi(172, dpi),
            tab_close_w: scale_for_dpi(16, dpi).max(14),
            tab_new_w: scale_for_dpi(24, dpi).max(20),
            splitter_px: scale_for_dpi(5, dpi).max(4),
            pad_x: scale_for_dpi(8, dpi),
            text_top_pad: scale_for_dpi(3, dpi),
            col_size_w: scale_for_dpi(96, dpi),
            col_date_w: scale_for_dpi(132, dpi),
            col_type_w: scale_for_dpi(128, dpi),
            icon_size: scale_for_dpi(16, dpi),
        })
    }
}

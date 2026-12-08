//! Per-DPI GDI resources (fonts, brushes, pens, scaled metrics).
//!
//! All GDI objects live in `Theme` and are rebuilt only on `WM_DPICHANGED`; nothing is
//! allocated per paint (docs/architecture.md §4.5).

#![deny(unsafe_code)]

use qx_win::gdi::rgb;
use qx_win::user::scale_for_dpi;
use qx_win::{Brush, Font, Pen, WinError};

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
    pub splitter_brush: Brush,
    pub splitter_active_brush: Brush,
    pub border_pen: Pen,
    pub active_border_pen: Pen,

    pub text_color: u32,
    pub dir_text_color: u32,
    pub muted_text_color: u32,
    pub error_text_color: u32,
    pub header_text_color: u32,

    pub row_height: i32,
    pub header_height: i32,
    pub splitter_px: i32,
    pub pad_x: i32,
    pub text_top_pad: i32,
    pub col_size_w: i32,
    pub col_date_w: i32,
}

impl Theme {
    pub fn for_dpi(dpi: u32) -> Result<Self, WinError> {
        let face: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
        let font_px = scale_for_dpi(13, dpi);
        let header_font_px = scale_for_dpi(13, dpi);

        Ok(Self {
            dpi,
            font: Font::create_ui(font_px, 400, &face)?,
            header_font: Font::create_ui(header_font_px, 600, &face)?,
            bg_brush: Brush::solid(rgb(255, 255, 255))?,
            alt_row_brush: Brush::solid(rgb(249, 250, 252))?,
            sel_brush: Brush::solid(rgb(204, 229, 247))?,
            header_bg_brush: Brush::solid(rgb(242, 244, 247))?,
            active_header_bg_brush: Brush::solid(rgb(224, 236, 249))?,
            splitter_brush: Brush::solid(rgb(218, 222, 228))?,
            splitter_active_brush: Brush::solid(rgb(138, 166, 200))?,
            border_pen: Pen::solid(1, rgb(212, 216, 222))?,
            active_border_pen: Pen::solid(1, rgb(76, 139, 212))?,

            text_color: rgb(28, 30, 34),
            dir_text_color: rgb(16, 78, 152),
            muted_text_color: rgb(104, 112, 122),
            error_text_color: rgb(184, 34, 34),
            header_text_color: rgb(32, 36, 42),

            row_height: scale_for_dpi(22, dpi).max(16),
            header_height: scale_for_dpi(28, dpi).max(20),
            splitter_px: scale_for_dpi(5, dpi).max(4),
            pad_x: scale_for_dpi(8, dpi),
            text_top_pad: scale_for_dpi(3, dpi),
            col_size_w: scale_for_dpi(96, dpi),
            col_date_w: scale_for_dpi(132, dpi),
        })
    }
}

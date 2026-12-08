//! RAII wrappers for GDI objects, device contexts, selection guards, and back buffers.

use std::marker::PhantomData;

use windows::Win32::Foundation::{COLORREF, HWND, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreatePen, CreateRectRgn, CreateSolidBrush, DEFAULT_CHARSET,
    DeleteDC, DeleteObject, ETO_CLIPPED, EndPaint, ExtTextOutW, FillRect, GetDC,
    GetTextExtentPoint32W, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN, HRGN, IntersectClipRect,
    LineTo, MoveToEx, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, ReleaseDC, RestoreDC, SRCCOPY,
    SaveDC, SelectClipRgn, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::core::PCWSTR;

use crate::{WideCStr, WinError};

/// Marker trait linking each GDI object kind to its Win32 handle type and debug counter.
pub trait GdiKind: Sized {
    type Raw: Copy;
    fn into_gdi_obj(raw: Self::Raw) -> HGDIOBJ;
    fn is_invalid(raw: Self::Raw) -> bool;
    #[cfg(debug_assertions)]
    fn counter() -> &'static std::sync::atomic::AtomicUsize;
}

pub enum FontKind {}
pub enum BrushKind {}
pub enum PenKind {}
pub enum BitmapKind {}
pub enum RegionKind {}

impl GdiKind for FontKind {
    type Raw = HFONT;
    fn into_gdi_obj(raw: HFONT) -> HGDIOBJ {
        raw.into()
    }
    fn is_invalid(raw: HFONT) -> bool {
        raw.is_invalid()
    }
    #[cfg(debug_assertions)]
    fn counter() -> &'static std::sync::atomic::AtomicUsize {
        &crate::counters::FONTS
    }
}

impl GdiKind for BrushKind {
    type Raw = HBRUSH;
    fn into_gdi_obj(raw: HBRUSH) -> HGDIOBJ {
        raw.into()
    }
    fn is_invalid(raw: HBRUSH) -> bool {
        raw.is_invalid()
    }
    #[cfg(debug_assertions)]
    fn counter() -> &'static std::sync::atomic::AtomicUsize {
        &crate::counters::BRUSHES
    }
}

impl GdiKind for PenKind {
    type Raw = HPEN;
    fn into_gdi_obj(raw: HPEN) -> HGDIOBJ {
        raw.into()
    }
    fn is_invalid(raw: HPEN) -> bool {
        raw.is_invalid()
    }
    #[cfg(debug_assertions)]
    fn counter() -> &'static std::sync::atomic::AtomicUsize {
        &crate::counters::PENS
    }
}

impl GdiKind for BitmapKind {
    type Raw = HBITMAP;
    fn into_gdi_obj(raw: HBITMAP) -> HGDIOBJ {
        raw.into()
    }
    fn is_invalid(raw: HBITMAP) -> bool {
        raw.is_invalid()
    }
    #[cfg(debug_assertions)]
    fn counter() -> &'static std::sync::atomic::AtomicUsize {
        &crate::counters::BITMAPS
    }
}

impl GdiKind for RegionKind {
    type Raw = HRGN;
    fn into_gdi_obj(raw: HRGN) -> HGDIOBJ {
        raw.into()
    }
    fn is_invalid(raw: HRGN) -> bool {
        raw.is_invalid()
    }
    #[cfg(debug_assertions)]
    fn counter() -> &'static std::sync::atomic::AtomicUsize {
        &crate::counters::REGIONS
    }
}

/// Generic owning wrapper for GDI objects destroyed via `DeleteObject`.
pub struct GdiObj<K: GdiKind> {
    raw: K::Raw,
}

impl<K: GdiKind> GdiObj<K> {
    /// Wraps a newly created GDI handle.
    ///
    /// # Safety
    /// `raw` must be a valid, owned GDI handle of kind `K` not currently selected into any DC.
    pub unsafe fn from_raw(raw: K::Raw) -> Result<Self, WinError> {
        if K::is_invalid(raw) {
            return Err(WinError::last());
        }
        #[cfg(debug_assertions)]
        crate::counters::inc(K::counter());
        Ok(Self { raw })
    }

    pub fn as_raw(&self) -> K::Raw {
        self.raw
    }
}

impl<K: GdiKind> Drop for GdiObj<K> {
    #[allow(clippy::disallowed_methods)] // GdiObj is the sole owner of DeleteObject.
    fn drop(&mut self) {
        // SAFETY: `self.raw` is exclusively owned and unselected (enforced by `Selected` borrows).
        let _ = unsafe { DeleteObject(K::into_gdi_obj(self.raw)) };
        #[cfg(debug_assertions)]
        crate::counters::dec(K::counter());
    }
}

pub type Font = GdiObj<FontKind>;
pub type Brush = GdiObj<BrushKind>;
pub type Pen = GdiObj<PenKind>;
pub type Bitmap = GdiObj<BitmapKind>;
pub type Region = GdiObj<RegionKind>;

impl Font {
    /// Creates a ClearType UI font with the given pixel height, weight, and validated UTF-16 face name.
    pub fn create_ui(height_px: i32, weight: i32, face: &WideCStr) -> Result<Self, WinError> {
        // SAFETY: `face` is validated NUL-terminated UTF-16.
        let h = unsafe {
            CreateFontW(
                -height_px.abs(),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                face.as_pcwstr(),
            )
        };
        // SAFETY: `CreateFontW` returned a freshly owned HFONT (checked inside `from_raw`).
        unsafe { Self::from_raw(h) }
    }
}

impl Brush {
    /// Creates a solid-color GDI brush from an `0x00BBGGRR` `COLORREF`.
    pub fn solid(rgb: u32) -> Result<Self, WinError> {
        // SAFETY: `CreateSolidBrush` has no preconditions.
        let h = unsafe { CreateSolidBrush(COLORREF(rgb)) };
        // SAFETY: `CreateSolidBrush` returned a freshly owned HBRUSH.
        unsafe { Self::from_raw(h) }
    }
}

impl Pen {
    /// Creates a solid 1px (or `width` px) GDI pen from an `0x00BBGGRR` `COLORREF`.
    pub fn solid(width: i32, rgb: u32) -> Result<Self, WinError> {
        // SAFETY: `CreatePen` has no preconditions.
        let h = unsafe { CreatePen(PS_SOLID, width, COLORREF(rgb)) };
        // SAFETY: `CreatePen` returned a freshly owned HPEN.
        unsafe { Self::from_raw(h) }
    }
}

impl Bitmap {
    /// Creates a device-compatible bitmap for the given window DC.
    pub fn compatible(dc: &WindowDc, width: i32, height: i32) -> Result<Self, WinError> {
        let w = width.max(1);
        let h = height.max(1);
        // SAFETY: `dc.raw` is a valid screen/window DC.
        let bmp = unsafe { CreateCompatibleBitmap(dc.raw, w, h) };
        // SAFETY: `CreateCompatibleBitmap` returned a freshly owned HBITMAP.
        unsafe { Self::from_raw(bmp) }
    }
}

impl Region {
    /// Creates a rectangular GDI clipping region.
    pub fn from_rect(rc: RECT) -> Result<Self, WinError> {
        // SAFETY: `CreateRectRgn` has no preconditions.
        let rgn = unsafe { CreateRectRgn(rc.left, rc.top, rc.right, rc.bottom) };
        // SAFETY: `CreateRectRgn` returned a freshly owned HRGN.
        unsafe { Self::from_raw(rgn) }
    }
}

/// Converts `(r, g, b)` bytes into a Win32 `COLORREF` (`0x00BBGGRR`).
#[inline]
pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// Owning wrapper for a memory device context (`CreateCompatibleDC` / `DeleteDC`).
pub struct MemDc {
    raw: HDC,
}

impl MemDc {
    /// Creates a memory DC compatible with `dc` (or the screen when `None`).
    pub fn compatible(dc: Option<&WindowDc>) -> Result<Self, WinError> {
        let src = dc.map(|d| d.raw);
        // SAFETY: `src` is either `None` (screen) or a valid borrowed DC.
        let raw = unsafe { CreateCompatibleDC(src) };
        if raw.is_invalid() {
            return Err(WinError::last());
        }
        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::MEM_DCS);
        Ok(Self { raw })
    }

    pub fn as_raw(&self) -> HDC {
        self.raw
    }

    /// Selects a GDI object into this DC and restores the previous object on drop.
    pub fn select<'a, K: GdiKind>(&'a self, obj: &'a GdiObj<K>) -> Selected<'a> {
        // SAFETY: Both `self.raw` and `obj.raw` remain alive for `'a`.
        let prev = unsafe { SelectObject(self.raw, K::into_gdi_obj(obj.raw)) };
        Selected {
            dc: self.raw,
            prev,
            _borrow: PhantomData,
        }
    }

    /// Saves DC state (including clip region) and restores it on drop. Creates zero GDI objects.
    pub fn save(&self) -> SavedDc<'_> {
        // SAFETY: `self.raw` is valid while borrowed.
        let saved = unsafe { SaveDC(self.raw) };
        SavedDc {
            dc: self.raw,
            saved,
            _borrow: PhantomData,
        }
    }

    /// Installs a clipping region and clears it on drop before the region can be destroyed.
    pub fn clip_region<'a>(&'a self, region: &'a Region) -> ClipGuard<'a> {
        // SAFETY: `self.raw` and `region.raw` are valid.
        unsafe {
            SelectClipRgn(self.raw, Some(region.raw));
        }
        ClipGuard {
            dc: self.raw,
            _borrow: PhantomData,
        }
    }

    /// Intersects the current clipping region with `rc`. Pair with `save()`.
    pub fn intersect_clip_rect(&self, rc: RECT) {
        // SAFETY: `self.raw` is valid.
        unsafe {
            IntersectClipRect(self.raw, rc.left, rc.top, rc.right, rc.bottom);
        }
    }

    pub fn set_bk_transparent(&self) {
        // SAFETY: `self.raw` is valid.
        unsafe {
            SetBkMode(self.raw, TRANSPARENT);
        }
    }

    pub fn set_text_color(&self, color: u32) {
        // SAFETY: `self.raw` is valid.
        unsafe {
            SetTextColor(self.raw, COLORREF(color));
        }
    }

    pub fn fill_rect(&self, rc: RECT, brush: &Brush) {
        // SAFETY: `self.raw` and `brush.raw` are valid.
        unsafe {
            FillRect(self.raw, &rc, brush.raw);
        }
    }

    /// Draws UTF-16 text clipped strictly to `clip_rect` with zero heap allocation.
    pub fn draw_text_utf16(&self, x: i32, y: i32, clip_rect: RECT, text: &[u16]) {
        if text.is_empty() {
            return;
        }
        let len = u32::try_from(text.len()).unwrap_or(u32::MAX);
        // SAFETY: `text` is a valid UTF-16 slice of length `len`; `ExtTextOutW` reads at most `len` code units.
        let _ = unsafe {
            ExtTextOutW(
                self.raw,
                x,
                y,
                ETO_CLIPPED,
                Some(&clip_rect),
                PCWSTR(text.as_ptr()),
                len,
                None,
            )
        };
    }

    /// Measures the pixel width of a UTF-16 string in the currently selected font.
    pub fn measure_text_width(&self, text: &[u16]) -> i32 {
        if text.is_empty() {
            return 0;
        }
        let mut sz = SIZE::default();
        // SAFETY: `self.raw` is valid and `text` is a valid UTF-16 slice.
        if unsafe { GetTextExtentPoint32W(self.raw, text, &mut sz) }.as_bool() {
            sz.cx
        } else {
            0
        }
    }

    /// Draws a straight line from `(x0, y0)` to `(x1, y1)` using the currently selected pen.
    pub fn draw_line(&self, x0: i32, y0: i32, x1: i32, y1: i32) {
        // SAFETY: `self.raw` is valid.
        unsafe {
            let _ = MoveToEx(self.raw, x0, y0, None);
            let _ = LineTo(self.raw, x1, y1);
        }
    }

    /// Copies a rectangle within this memory DC (used for blit scrolling).
    pub fn bit_blt_self(
        &self,
        dst_x: i32,
        dst_y: i32,
        width: i32,
        height: i32,
        src_x: i32,
        src_y: i32,
    ) {
        if width <= 0 || height <= 0 {
            return;
        }
        // SAFETY: Self-blit within a valid memory DC is defined by GDI.
        let _ = unsafe {
            BitBlt(
                self.raw,
                dst_x,
                dst_y,
                width,
                height,
                Some(self.raw),
                src_x,
                src_y,
                SRCCOPY,
            )
        };
    }
}

impl Drop for MemDc {
    #[allow(clippy::disallowed_methods)] // MemDc is the sole owner of DeleteDC.
    fn drop(&mut self) {
        // SAFETY: `self.raw` was created by `CreateCompatibleDC` and is exclusively owned.
        let _ = unsafe { DeleteDC(self.raw) };
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::MEM_DCS);
    }
}

/// Owning wrapper for a window/screen device context (`GetDC` / `ReleaseDC`).
pub struct WindowDc {
    hwnd: Option<HWND>,
    raw: HDC,
}

impl WindowDc {
    /// Acquires the client DC for `hwnd`, or the screen DC when `None`.
    pub fn get(hwnd: Option<HWND>) -> Result<Self, WinError> {
        // SAFETY: `GetDC` is safe for any valid HWND or `None`.
        let raw = unsafe { GetDC(hwnd) };
        if raw.is_invalid() {
            return Err(WinError::last());
        }
        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::WINDOW_DCS);
        Ok(Self { hwnd, raw })
    }

    pub fn as_raw(&self) -> HDC {
        self.raw
    }
}

impl Drop for WindowDc {
    #[allow(clippy::disallowed_methods)] // WindowDc is the sole owner of ReleaseDC.
    fn drop(&mut self) {
        // SAFETY: Matches the `GetDC(self.hwnd)` call that acquired `self.raw`.
        let _ = unsafe { ReleaseDC(self.hwnd, self.raw) };
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::WINDOW_DCS);
    }
}

/// Owning wrapper for a `WM_PAINT` device context (`BeginPaint` / `EndPaint`).
pub struct PaintDc {
    hwnd: HWND,
    ps: PAINTSTRUCT,
    raw: HDC,
}

impl PaintDc {
    /// Calls `BeginPaint` and guarantees `EndPaint` on drop.
    pub fn begin(hwnd: HWND) -> Result<Self, WinError> {
        let mut ps = PAINTSTRUCT::default();
        // SAFETY: `hwnd` is the window currently handling `WM_PAINT`.
        let raw = unsafe { BeginPaint(hwnd, &mut ps) };
        if raw.is_invalid() {
            return Err(WinError::last());
        }
        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::PAINT_DCS);
        Ok(Self { hwnd, ps, raw })
    }

    pub fn paint_rect(&self) -> RECT {
        self.ps.rcPaint
    }

    pub fn fill_rect(&self, rc: RECT, brush: &Brush) {
        // SAFETY: `self.raw` and `brush.raw` are valid.
        unsafe {
            FillRect(self.raw, &rc, brush.raw);
        }
    }

    pub fn select<'a, K: GdiKind>(&'a self, obj: &'a GdiObj<K>) -> Selected<'a> {
        // SAFETY: Both `self.raw` and `obj.raw` remain alive for `'a`.
        let prev = unsafe { SelectObject(self.raw, K::into_gdi_obj(obj.raw)) };
        Selected {
            dc: self.raw,
            prev,
            _borrow: PhantomData,
        }
    }

    pub fn set_bk_transparent(&self) {
        // SAFETY: `self.raw` is valid.
        unsafe {
            SetBkMode(self.raw, TRANSPARENT);
        }
    }

    pub fn set_text_color(&self, color: u32) {
        // SAFETY: `self.raw` is valid.
        unsafe {
            SetTextColor(self.raw, COLORREF(color));
        }
    }

    pub fn draw_text_utf16(&self, x: i32, y: i32, clip_rect: RECT, text: &[u16]) {
        if text.is_empty() {
            return;
        }
        let len = u32::try_from(text.len()).unwrap_or(u32::MAX);
        // SAFETY: `text` is a valid UTF-16 slice of length `len`.
        let _ = unsafe {
            ExtTextOutW(
                self.raw,
                x,
                y,
                ETO_CLIPPED,
                Some(&clip_rect),
                PCWSTR(text.as_ptr()),
                len,
                None,
            )
        };
    }

    pub fn draw_line(&self, x0: i32, y0: i32, x1: i32, y1: i32) {
        // SAFETY: `self.raw` is valid.
        unsafe {
            let _ = MoveToEx(self.raw, x0, y0, None);
            let _ = LineTo(self.raw, x1, y1);
        }
    }

    /// Blits a rectangle from `src` (`MemDc`) onto this window's paint DC.
    pub fn present_from(&self, src: &MemDc, width: i32, height: i32) {
        if width <= 0 || height <= 0 {
            return;
        }
        // SAFETY: Both `self.raw` and `src.raw` are valid DCs.
        let _ = unsafe { BitBlt(self.raw, 0, 0, width, height, Some(src.raw), 0, 0, SRCCOPY) };
    }
}

impl Drop for PaintDc {
    #[allow(clippy::disallowed_methods)] // PaintDc is the sole owner of EndPaint.
    fn drop(&mut self) {
        // SAFETY: Matches `BeginPaint(self.hwnd, &mut self.ps)`.
        let _ = unsafe { EndPaint(self.hwnd, &self.ps) };
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::PAINT_DCS);
    }
}

/// RAII guard restoring the previously selected GDI object when dropped.
pub struct Selected<'a> {
    dc: HDC,
    prev: HGDIOBJ,
    _borrow: PhantomData<&'a ()>,
}

impl Drop for Selected<'_> {
    fn drop(&mut self) {
        if !self.prev.is_invalid() {
            // SAFETY: `self.dc` is borrowed for `'a` and `self.prev` was previously selected in it.
            unsafe {
                SelectObject(self.dc, self.prev);
            }
        }
    }
}

/// RAII guard restoring `SaveDC` state on drop without allocating any GDI region handle.
pub struct SavedDc<'a> {
    dc: HDC,
    saved: i32,
    _borrow: PhantomData<&'a ()>,
}

impl Drop for SavedDc<'_> {
    fn drop(&mut self) {
        if self.saved != 0 {
            // SAFETY: `self.dc` is borrowed for `'a` and `self.saved` came from `SaveDC`.
            let _ = unsafe { RestoreDC(self.dc, self.saved) };
        }
    }
}

/// RAII guard clearing the DC clipping region before the `Region` can be dropped.
pub struct ClipGuard<'a> {
    dc: HDC,
    _borrow: PhantomData<&'a ()>,
}

impl Drop for ClipGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.dc` is borrowed for `'a`.
        unsafe {
            SelectClipRgn(self.dc, None);
        }
    }
}

/// Double-buffered GDI surface owning a `MemDc` and its selected `Bitmap`.
///
/// Guarantees the stock 1x1 bitmap is re-selected before the backing `Bitmap` and `MemDc` are
/// dropped so GDI never leaks a selected bitmap.
pub struct BackBuffer {
    dc: MemDc,
    bmp: Option<Bitmap>,
    old_bmp: HGDIOBJ,
    width: i32,
    height: i32,
}

impl BackBuffer {
    /// Creates a new back buffer compatible with `hwnd` (or screen if `None`).
    pub fn new(hwnd: Option<HWND>, width: i32, height: i32) -> Result<Self, WinError> {
        let w = width.max(1);
        let h = height.max(1);
        let wdc = WindowDc::get(hwnd)?;
        let dc = MemDc::compatible(Some(&wdc))?;
        let bmp = Bitmap::compatible(&wdc, w, h)?;
        // SAFETY: `dc` and `bmp` are valid; `old_bmp` will be restored in `Drop` / `resize`.
        let old_bmp = unsafe { SelectObject(dc.as_raw(), bmp.as_raw().into()) };
        dc.set_bk_transparent();
        Ok(Self {
            dc,
            bmp: Some(bmp),
            old_bmp,
            width: w,
            height: h,
        })
    }

    /// Resizes the back buffer if dimensions changed, safely unselecting and freeing the old bitmap.
    pub fn resize(
        &mut self,
        hwnd: Option<HWND>,
        width: i32,
        height: i32,
    ) -> Result<bool, WinError> {
        let w = width.max(1);
        let h = height.max(1);
        if w == self.width && h == self.height {
            return Ok(false);
        }
        let wdc = WindowDc::get(hwnd)?;
        let new_bmp = Bitmap::compatible(&wdc, w, h)?;
        // Select the new bitmap BEFORE dropping the old one, keeping `old_bmp` as the original stock object.
        // SAFETY: Both `self.dc` and `new_bmp` are valid.
        unsafe {
            SelectObject(self.dc.as_raw(), new_bmp.as_raw().into());
        }
        // Old bitmap is no longer selected into any DC, so replacing drops it cleanly via `DeleteObject`.
        self.bmp = Some(new_bmp);
        self.width = w;
        self.height = h;
        Ok(true)
    }

    pub fn width(&self) -> i32 {
        self.width
    }

    pub fn height(&self) -> i32 {
        self.height
    }

    pub fn dc(&self) -> &MemDc {
        &self.dc
    }
}

impl Drop for BackBuffer {
    fn drop(&mut self) {
        if !self.old_bmp.is_invalid() {
            // SAFETY: Restore the original stock bitmap so `self.bmp` is unselected before deletion.
            unsafe {
                SelectObject(self.dc.as_raw(), self.old_bmp);
            }
            self.old_bmp = HGDIOBJ::default();
        }
        // Drop bitmap explicitly while `self.dc` is still alive.
        self.bmp = None;
    }
}

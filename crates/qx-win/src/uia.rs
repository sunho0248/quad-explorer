//! Minimal UI Automation provider for the custom-drawn file list (docs/architecture.md §1.2).
//!
//! Tree per list pane window:
//! `List` (Selection, Grid, Table) -> `Header` -> 4 x `HeaderItem` (Invoke = sort), and
//! `List` -> N x `ListItem` (SelectionItem, Invoke, ScrollItem) -> 4 x `Text` cell (GridItem,
//! TableItem). Elements are created on demand and hold only the window handle and indices (a row
//! also remembers its item, see `UiaItem`), so a
//! 100,000-row folder costs nothing until a client asks, and nothing runs while idle.
//!
//! The data comes from the app through the safe `UiaListSource` trait. Providers are
//! non-agile and report `ProviderOptions_UseComThreading`, so COM delivers every call on the UI
//! (STA) thread that created the window; the app's source reads its UI-thread state there.

// Win32 constant names (`UIA_NamePropertyId`, ...) are matched as patterns.
#![allow(non_upper_case_globals)]

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Com::SAFEARRAY;
use windows::Win32::System::Ole::{SafeArrayCreateVector, SafeArrayDestroy, SafeArrayPutElement};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_BSTR, VT_I4, VT_UNKNOWN};
use windows::Win32::UI::Accessibility::*;
use windows::core::{BSTR, Error, IUnknown, IUnknownImpl, Interface, Result, implement};

/// Number of columns (Name, Size, Modified, Type).
pub const COLUMNS: usize = 4;

/// List-level data for one pane window.
pub struct UiaList {
    /// Accessible name of the list (for example the folder path).
    pub name: Vec<u16>,
    pub rows: usize,
    pub selected: Option<usize>,
    /// True when the list window has keyboard focus.
    pub has_focus: bool,
}

/// One row: its accessible name (name plus column values, so screen readers speak the columns
/// on focus), the cell texts, and its screen rectangle (`None` when scrolled out of view).
pub struct UiaRow {
    /// Which item sits in this row now; actions on a row provider check it is still the same.
    pub item: UiaItem,
    pub name: Vec<u16>,
    pub cells: [Vec<u16>; COLUMNS],
    pub selected: bool,
    pub rect: Option<RECT>,
}

/// Identity of a list item: the pane's load generation and the item's file name (unique within
/// one folder listing). A row provider remembers the item it was created for, so a sort, a
/// streamed batch or a watcher update that moves another item into its row cannot redirect it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiaItem {
    pub generation: u64,
    pub name: Vec<u16>,
}

/// One column header: name, sort status text (empty if unsorted) and screen rectangle.
pub struct UiaColumn {
    pub name: Vec<u16>,
    pub status: Vec<u16>,
    pub rect: RECT,
}

/// What lies under a screen point.
pub enum UiaHit {
    Header(usize),
    Row(usize),
}

/// App-side data and actions. Every method gets the list window as `isize` and must return
/// `None` / do nothing if the window or row is gone (never panic).
pub trait UiaListSource: Sync + 'static {
    fn list(&self, hwnd: isize) -> Option<UiaList>;
    fn row(&self, hwnd: isize, row: usize) -> Option<UiaRow>;
    /// Current row of `item`, or `None` if it is gone (other load generation, removed, renamed).
    fn row_of_item(&self, hwnd: isize, item: &UiaItem) -> Option<usize>;
    fn columns(&self, hwnd: isize) -> Option<[UiaColumn; COLUMNS]>;
    fn hit_test(&self, hwnd: isize, screen_x: i32, screen_y: i32) -> Option<UiaHit>;
    /// Selects (and focuses) `row`, or clears the selection.
    fn select(&self, hwnd: isize, row: Option<usize>);
    /// Opens `item`, last seen at `row` (asynchronously: the app must check `item` again before
    /// it activates anything, and do nothing if it is gone). Returns `false` if the request was
    /// not accepted (for example one is already pending).
    fn invoke(&self, hwnd: isize, row: usize, item: UiaItem) -> bool;
    fn scroll_into_view(&self, hwnd: isize, row: usize);
    /// Sorts by `column` (header item Invoke).
    fn sort(&self, hwnd: isize, column: usize);
    fn focus(&self, hwnd: isize);
}

#[derive(Clone, Copy)]
struct Ctx {
    hwnd: isize,
    src: &'static dyn UiaListSource,
}

fn gone() -> Error {
    Error::from_hresult(windows::core::HRESULT(UIA_E_ELEMENTNOTAVAILABLE as i32))
}

fn var_i32(v: i32) -> VARIANT {
    let mut out = VARIANT::default();
    // SAFETY: writing the discriminant and matching union member of a fresh VARIANT.
    unsafe {
        let inner = &mut *out.Anonymous.Anonymous;
        inner.vt = VT_I4;
        inner.Anonymous.lVal = v;
    }
    out
}

fn var_bool(v: bool) -> VARIANT {
    let mut out = VARIANT::default();
    // SAFETY: as above; VARIANT_BOOL true is -1.
    unsafe {
        let inner = &mut *out.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = windows::Win32::Foundation::VARIANT_BOOL(if v { -1 } else { 0 });
    }
    out
}

fn var_str(s: &[u16]) -> VARIANT {
    let mut out = VARIANT::default();
    // SAFETY: as above; the caller (UIA) takes ownership of the BSTR and frees it.
    unsafe {
        let inner = &mut *out.Anonymous.Anonymous;
        inner.vt = VT_BSTR;
        inner.Anonymous.bstrVal = core::mem::ManuallyDrop::new(BSTR::from_wide(s));
    }
    out
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// Fills the new array `sa` with `fill`. On success the caller owns it; on any failure it is
/// destroyed here, which also releases every COM reference already stored in it.
///
/// # Safety
/// `sa` must be null or a `SAFEARRAY` this function may own and destroy.
unsafe fn filled(
    sa: *mut SAFEARRAY,
    fill: impl FnOnce(*mut SAFEARRAY) -> Result<()>,
) -> Result<*mut SAFEARRAY> {
    if sa.is_null() {
        return Err(Error::from_hresult(
            windows::Win32::Foundation::E_OUTOFMEMORY,
        ));
    }
    if let Err(e) = fill(sa) {
        // SAFETY: `sa` is ours and was never handed out.
        let _ = unsafe { SafeArrayDestroy(sa) };
        return Err(e);
    }
    Ok(sa)
}

/// Runtime-id parts for an item: load generation and a 64-bit hash of its name, so the id stays
/// the same when the item moves to another row (sort, batch, watcher update).
fn item_id(item: &UiaItem) -> [i32; 3] {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    item.name.hash(&mut h);
    let h = h.finish();
    [item.generation as i32, (h >> 32) as i32, h as i32]
}

/// `SAFEARRAY` of `VT_I4` runtime-id parts (`UiaAppendRuntimeId` first). Caller frees it.
fn runtime_id(parts: &[i32]) -> Result<*mut SAFEARRAY> {
    // SAFETY: a vector of `parts.len() + 1` i32, every index written is in range.
    unsafe {
        filled(
            SafeArrayCreateVector(VT_I4, 0, parts.len() as u32 + 1),
            |sa| {
                let append = UiaAppendRuntimeId as i32;
                SafeArrayPutElement(sa, &0, (&append as *const i32).cast())?;
                for (i, p) in parts.iter().enumerate() {
                    let idx = i as i32 + 1;
                    SafeArrayPutElement(sa, &idx, (p as *const i32).cast())?;
                }
                Ok(())
            },
        )
    }
}

/// `SAFEARRAY` of `VT_UNKNOWN` providers (each AddRef'd by `SafeArrayPutElement`).
fn provider_array(items: &[IRawElementProviderSimple]) -> Result<*mut SAFEARRAY> {
    // SAFETY: vector of `items.len()` IUnknown slots, each filled with a live interface pointer.
    unsafe {
        filled(
            SafeArrayCreateVector(VT_UNKNOWN, 0, items.len() as u32),
            |sa| {
                for (i, it) in items.iter().enumerate() {
                    let idx = i as i32;
                    let unk: IUnknown = it.cast()?;
                    SafeArrayPutElement(sa, &idx, unk.as_raw())?;
                }
                Ok(())
            },
        )
    }
}

fn to_uia_rect(rc: Option<RECT>) -> UiaRect {
    match rc {
        Some(r) => UiaRect {
            left: f64::from(r.left),
            top: f64::from(r.top),
            width: f64::from((r.right - r.left).max(0)),
            height: f64::from((r.bottom - r.top).max(0)),
        },
        None => UiaRect::default(),
    }
}

fn frag(p: IRawElementProviderSimple) -> Result<IRawElementProviderFragment> {
    p.cast()
}

// ---------------------------------------------------------------------------------------------
// Constructors

fn list_el(ctx: Ctx) -> IRawElementProviderSimple {
    ListElement { ctx }.into()
}
fn header_el(ctx: Ctx) -> IRawElementProviderSimple {
    HeaderElement { ctx }.into()
}
fn header_item_el(ctx: Ctx, col: usize) -> IRawElementProviderSimple {
    HeaderItemElement { ctx, col }.into()
}
fn row_el(ctx: Ctx, row: usize) -> IRawElementProviderSimple {
    RowElement {
        at: Pinned::at(ctx, row),
    }
    .into()
}
fn cell_el(ctx: Ctx, row: usize, col: usize) -> IRawElementProviderSimple {
    CellElement {
        at: Pinned::at(ctx, row),
        col,
    }
    .into()
}

/// The list item a row or cell provider stands for, captured when it was created. Every call
/// resolves it again: if the item moved (sort, streamed batch, watcher update) the provider
/// follows it to its current row; if it is gone, the call fails with
/// `UIA_E_ELEMENTNOTAVAILABLE`. It never acts on whatever other item now sits in the old row.
struct Pinned {
    ctx: Ctx,
    item: Option<UiaItem>,
    /// Last known row: checked first, so an unmoved item resolves in O(1).
    hint: std::sync::atomic::AtomicUsize,
}

impl Pinned {
    fn at(ctx: Ctx, row: usize) -> Self {
        Self {
            ctx,
            item: ctx.src.row(ctx.hwnd, row).map(|r| r.item),
            hint: std::sync::atomic::AtomicUsize::new(row),
        }
    }

    fn same(&self) -> Self {
        Self {
            ctx: self.ctx,
            item: self.item.clone(),
            hint: std::sync::atomic::AtomicUsize::new(self.hint()),
        }
    }

    fn hint(&self) -> usize {
        self.hint.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The item's current row index and data.
    fn resolve(&self) -> Result<(usize, UiaRow)> {
        let item = self.item.as_ref().ok_or_else(gone)?;
        let (src, hwnd) = (self.ctx.src, self.ctx.hwnd);
        let hint = self.hint();
        if let Some(row) = src.row(hwnd, hint).filter(|r| &r.item == item) {
            return Ok((hint, row));
        }
        let at = src.row_of_item(hwnd, item).ok_or_else(gone)?;
        let row = src
            .row(hwnd, at)
            .filter(|r| &r.item == item)
            .ok_or_else(gone)?;
        self.hint.store(at, std::sync::atomic::Ordering::Relaxed);
        Ok((at, row))
    }
}

const OPTIONS: ProviderOptions =
    ProviderOptions(ProviderOptions_ServerSideProvider.0 | ProviderOptions_UseComThreading.0);

// ---------------------------------------------------------------------------------------------
// List (fragment root)

#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IRawElementProviderFragmentRoot,
    ISelectionProvider,
    IGridProvider,
    ITableProvider,
    Agile = false
)]
struct ListElement {
    ctx: Ctx,
}

impl IRawElementProviderSimple_Impl for ListElement_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(OPTIONS)
    }
    fn GetPatternProvider(&self, id: UIA_PATTERN_ID) -> Result<IUnknown> {
        if id == UIA_SelectionPatternId || id == UIA_GridPatternId || id == UIA_TablePatternId {
            let me: IRawElementProviderSimple = self.to_interface();
            return me.cast();
        }
        Err(Error::empty())
    }
    fn GetPropertyValue(&self, id: UIA_PROPERTY_ID) -> Result<VARIANT> {
        let Some(list) = self.ctx.src.list(self.ctx.hwnd) else {
            return Ok(VARIANT::default());
        };
        Ok(match id {
            UIA_ControlTypePropertyId => var_i32(UIA_ListControlTypeId.0),
            UIA_NamePropertyId => var_str(&list.name),
            UIA_AutomationIdPropertyId => var_str(&wide("FileList")),
            UIA_IsKeyboardFocusablePropertyId => var_bool(true),
            UIA_HasKeyboardFocusPropertyId => var_bool(list.has_focus && list.selected.is_none()),
            _ => VARIANT::default(),
        })
    }
    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        // SAFETY: `hwnd` is the list window this provider was returned for.
        unsafe { UiaHostProviderFromHwnd(HWND(self.ctx.hwnd as *mut core::ffi::c_void)) }
    }
}

impl IRawElementProviderFragment_Impl for ListElement_Impl {
    fn Navigate(&self, dir: NavigateDirection) -> Result<IRawElementProviderFragment> {
        let rows = self.ctx.src.list(self.ctx.hwnd).ok_or_else(gone)?.rows;
        match dir {
            NavigateDirection_FirstChild => frag(header_el(self.ctx)),
            NavigateDirection_LastChild if rows > 0 => frag(row_el(self.ctx, rows - 1)),
            NavigateDirection_LastChild => frag(header_el(self.ctx)),
            _ => Err(Error::empty()),
        }
    }
    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        Ok(core::ptr::null_mut()) // the host window provides it
    }
    fn BoundingRectangle(&self) -> Result<UiaRect> {
        Ok(UiaRect::default()) // the host window provides it
    }
    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Ok(core::ptr::null_mut())
    }
    fn SetFocus(&self) -> Result<()> {
        self.ctx.src.focus(self.ctx.hwnd);
        Ok(())
    }
    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        let me: IRawElementProviderSimple = self.to_interface();
        me.cast()
    }
}

impl IRawElementProviderFragmentRoot_Impl for ListElement_Impl {
    fn ElementProviderFromPoint(&self, x: f64, y: f64) -> Result<IRawElementProviderFragment> {
        match self.ctx.src.hit_test(self.ctx.hwnd, x as i32, y as i32) {
            Some(UiaHit::Header(c)) => frag(header_item_el(self.ctx, c)),
            Some(UiaHit::Row(r)) => frag(row_el(self.ctx, r)),
            None => Err(Error::empty()),
        }
    }
    fn GetFocus(&self) -> Result<IRawElementProviderFragment> {
        let list = self.ctx.src.list(self.ctx.hwnd).ok_or_else(gone)?;
        match list.selected {
            Some(r) if r < list.rows => frag(row_el(self.ctx, r)),
            _ => Err(Error::empty()),
        }
    }
}

impl ISelectionProvider_Impl for ListElement_Impl {
    fn GetSelection(&self) -> Result<*mut SAFEARRAY> {
        let list = self.ctx.src.list(self.ctx.hwnd).ok_or_else(gone)?;
        match list.selected {
            Some(r) if r < list.rows => provider_array(&[row_el(self.ctx, r)]),
            _ => provider_array(&[]),
        }
    }
    fn CanSelectMultiple(&self) -> Result<windows::core::BOOL> {
        Ok(false.into())
    }
    fn IsSelectionRequired(&self) -> Result<windows::core::BOOL> {
        Ok(false.into())
    }
}

impl IGridProvider_Impl for ListElement_Impl {
    fn GetItem(&self, row: i32, column: i32) -> Result<IRawElementProviderSimple> {
        let rows = self.ctx.src.list(self.ctx.hwnd).ok_or_else(gone)?.rows;
        let (Ok(r), Ok(c)) = (usize::try_from(row), usize::try_from(column)) else {
            return Err(Error::from_hresult(
                windows::Win32::Foundation::E_INVALIDARG,
            ));
        };
        if r >= rows || c >= COLUMNS {
            return Err(Error::from_hresult(
                windows::Win32::Foundation::E_INVALIDARG,
            ));
        }
        Ok(cell_el(self.ctx, r, c))
    }
    fn RowCount(&self) -> Result<i32> {
        let rows = self.ctx.src.list(self.ctx.hwnd).ok_or_else(gone)?.rows;
        Ok(i32::try_from(rows).unwrap_or(i32::MAX))
    }
    fn ColumnCount(&self) -> Result<i32> {
        Ok(COLUMNS as i32)
    }
}

impl ITableProvider_Impl for ListElement_Impl {
    fn GetRowHeaders(&self) -> Result<*mut SAFEARRAY> {
        provider_array(&[])
    }
    fn GetColumnHeaders(&self) -> Result<*mut SAFEARRAY> {
        let items: Vec<_> = (0..COLUMNS).map(|c| header_item_el(self.ctx, c)).collect();
        provider_array(&items)
    }
    fn RowOrColumnMajor(&self) -> Result<RowOrColumnMajor> {
        Ok(RowOrColumnMajor_RowMajor)
    }
}

// ---------------------------------------------------------------------------------------------
// Header and header items

#[implement(IRawElementProviderSimple, IRawElementProviderFragment, Agile = false)]
struct HeaderElement {
    ctx: Ctx,
}

impl IRawElementProviderSimple_Impl for HeaderElement_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(OPTIONS)
    }
    fn GetPatternProvider(&self, _id: UIA_PATTERN_ID) -> Result<IUnknown> {
        Err(Error::empty())
    }
    fn GetPropertyValue(&self, id: UIA_PROPERTY_ID) -> Result<VARIANT> {
        Ok(match id {
            UIA_ControlTypePropertyId => var_i32(UIA_HeaderControlTypeId.0),
            UIA_NamePropertyId => var_str(&wide("Columns")),
            _ => VARIANT::default(),
        })
    }
    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        Err(Error::empty())
    }
}

impl IRawElementProviderFragment_Impl for HeaderElement_Impl {
    fn Navigate(&self, dir: NavigateDirection) -> Result<IRawElementProviderFragment> {
        let rows = self.ctx.src.list(self.ctx.hwnd).ok_or_else(gone)?.rows;
        match dir {
            NavigateDirection_Parent => frag(list_el(self.ctx)),
            NavigateDirection_NextSibling if rows > 0 => frag(row_el(self.ctx, 0)),
            NavigateDirection_FirstChild => frag(header_item_el(self.ctx, 0)),
            NavigateDirection_LastChild => frag(header_item_el(self.ctx, COLUMNS - 1)),
            _ => Err(Error::empty()),
        }
    }
    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        runtime_id(&[1])
    }
    fn BoundingRectangle(&self) -> Result<UiaRect> {
        let cols = self.ctx.src.columns(self.ctx.hwnd).ok_or_else(gone)?;
        Ok(to_uia_rect(Some(RECT {
            left: cols[0].rect.left,
            top: cols[0].rect.top,
            right: cols[COLUMNS - 1].rect.right,
            bottom: cols[0].rect.bottom,
        })))
    }
    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Ok(core::ptr::null_mut())
    }
    fn SetFocus(&self) -> Result<()> {
        Ok(())
    }
    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        list_el(self.ctx).cast()
    }
}

#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IInvokeProvider,
    Agile = false
)]
struct HeaderItemElement {
    ctx: Ctx,
    col: usize,
}

impl IRawElementProviderSimple_Impl for HeaderItemElement_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(OPTIONS)
    }
    fn GetPatternProvider(&self, id: UIA_PATTERN_ID) -> Result<IUnknown> {
        if id == UIA_InvokePatternId {
            let me: IRawElementProviderSimple = self.to_interface();
            return me.cast();
        }
        Err(Error::empty())
    }
    fn GetPropertyValue(&self, id: UIA_PROPERTY_ID) -> Result<VARIANT> {
        let cols = self.ctx.src.columns(self.ctx.hwnd).ok_or_else(gone)?;
        let col = cols.get(self.col).ok_or_else(gone)?;
        Ok(match id {
            UIA_ControlTypePropertyId => var_i32(UIA_HeaderItemControlTypeId.0),
            UIA_NamePropertyId => var_str(&col.name),
            UIA_ItemStatusPropertyId => var_str(&col.status),
            _ => VARIANT::default(),
        })
    }
    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        Err(Error::empty())
    }
}

impl IRawElementProviderFragment_Impl for HeaderItemElement_Impl {
    fn Navigate(&self, dir: NavigateDirection) -> Result<IRawElementProviderFragment> {
        match dir {
            NavigateDirection_Parent => frag(header_el(self.ctx)),
            NavigateDirection_NextSibling if self.col + 1 < COLUMNS => {
                frag(header_item_el(self.ctx, self.col + 1))
            }
            NavigateDirection_PreviousSibling if self.col > 0 => {
                frag(header_item_el(self.ctx, self.col - 1))
            }
            _ => Err(Error::empty()),
        }
    }
    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        runtime_id(&[2, self.col as i32])
    }
    fn BoundingRectangle(&self) -> Result<UiaRect> {
        let cols = self.ctx.src.columns(self.ctx.hwnd).ok_or_else(gone)?;
        Ok(to_uia_rect(cols.get(self.col).map(|c| c.rect)))
    }
    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Ok(core::ptr::null_mut())
    }
    fn SetFocus(&self) -> Result<()> {
        Ok(())
    }
    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        list_el(self.ctx).cast()
    }
}

impl IInvokeProvider_Impl for HeaderItemElement_Impl {
    fn Invoke(&self) -> Result<()> {
        self.ctx.src.sort(self.ctx.hwnd, self.col);
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Rows

#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    ISelectionItemProvider,
    IInvokeProvider,
    IScrollItemProvider,
    Agile = false
)]
struct RowElement {
    at: Pinned,
}

impl IRawElementProviderSimple_Impl for RowElement_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(OPTIONS)
    }
    fn GetPatternProvider(&self, id: UIA_PATTERN_ID) -> Result<IUnknown> {
        if id == UIA_SelectionItemPatternId
            || id == UIA_InvokePatternId
            || id == UIA_ScrollItemPatternId
        {
            let me: IRawElementProviderSimple = self.to_interface();
            return me.cast();
        }
        Err(Error::empty())
    }
    fn GetPropertyValue(&self, id: UIA_PROPERTY_ID) -> Result<VARIANT> {
        let ctx = self.at.ctx;
        let (r, row) = self.at.resolve()?;
        let list = ctx.src.list(ctx.hwnd).ok_or_else(gone)?;
        Ok(match id {
            UIA_ControlTypePropertyId => var_i32(UIA_ListItemControlTypeId.0),
            UIA_NamePropertyId => var_str(&row.name),
            UIA_IsKeyboardFocusablePropertyId => var_bool(true),
            UIA_HasKeyboardFocusPropertyId => var_bool(list.has_focus && list.selected == Some(r)),
            UIA_IsOffscreenPropertyId => var_bool(row.rect.is_none()),
            UIA_PositionInSetPropertyId => var_i32(i32::try_from(r + 1).unwrap_or(i32::MAX)),
            UIA_SizeOfSetPropertyId => var_i32(i32::try_from(list.rows).unwrap_or(i32::MAX)),
            _ => VARIANT::default(),
        })
    }
    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        Err(Error::empty())
    }
}

impl IRawElementProviderFragment_Impl for RowElement_Impl {
    fn Navigate(&self, dir: NavigateDirection) -> Result<IRawElementProviderFragment> {
        let ctx = self.at.ctx;
        let (r, _) = self.at.resolve()?;
        let rows = ctx.src.list(ctx.hwnd).ok_or_else(gone)?.rows;
        let cell = |col| -> IRawElementProviderSimple {
            CellElement {
                at: self.at.same(),
                col,
            }
            .into()
        };
        match dir {
            NavigateDirection_Parent => frag(list_el(ctx)),
            NavigateDirection_NextSibling if r + 1 < rows => frag(row_el(ctx, r + 1)),
            NavigateDirection_PreviousSibling if r == 0 => frag(header_el(ctx)),
            NavigateDirection_PreviousSibling => frag(row_el(ctx, r - 1)),
            NavigateDirection_FirstChild => frag(cell(0)),
            NavigateDirection_LastChild => frag(cell(COLUMNS - 1)),
            _ => Err(Error::empty()),
        }
    }
    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        let [g, hi, lo] = item_id(&self.at.resolve()?.1.item);
        runtime_id(&[3, g, hi, lo])
    }
    fn BoundingRectangle(&self) -> Result<UiaRect> {
        let (_, row) = self.at.resolve()?;
        Ok(to_uia_rect(row.rect))
    }
    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Ok(core::ptr::null_mut())
    }
    fn SetFocus(&self) -> Result<()> {
        let (r, _) = self.at.resolve()?;
        self.at.ctx.src.select(self.at.ctx.hwnd, Some(r));
        Ok(())
    }
    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        list_el(self.at.ctx).cast()
    }
}

impl ISelectionItemProvider_Impl for RowElement_Impl {
    fn Select(&self) -> Result<()> {
        let (r, _) = self.at.resolve()?;
        self.at.ctx.src.select(self.at.ctx.hwnd, Some(r));
        Ok(())
    }
    fn AddToSelection(&self) -> Result<()> {
        self.Select()
    }
    fn RemoveFromSelection(&self) -> Result<()> {
        let ctx = self.at.ctx;
        let (r, _) = self.at.resolve()?;
        let list = ctx.src.list(ctx.hwnd).ok_or_else(gone)?;
        if list.selected == Some(r) {
            ctx.src.select(ctx.hwnd, None);
        }
        Ok(())
    }
    fn IsSelected(&self) -> Result<windows::core::BOOL> {
        let (_, row) = self.at.resolve()?;
        Ok(row.selected.into())
    }
    fn SelectionContainer(&self) -> Result<IRawElementProviderSimple> {
        Ok(list_el(self.at.ctx))
    }
}

impl IInvokeProvider_Impl for RowElement_Impl {
    fn Invoke(&self) -> Result<()> {
        let (r, row) = self.at.resolve()?;
        if !self.at.ctx.src.invoke(self.at.ctx.hwnd, r, row.item) {
            return Err(Error::from_hresult(windows::core::HRESULT(
                UIA_E_INVALIDOPERATION as i32,
            )));
        }
        Ok(())
    }
}

impl IScrollItemProvider_Impl for RowElement_Impl {
    fn ScrollIntoView(&self) -> Result<()> {
        let (r, _) = self.at.resolve()?;
        self.at.ctx.src.scroll_into_view(self.at.ctx.hwnd, r);
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Cells

#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IGridItemProvider,
    ITableItemProvider,
    Agile = false
)]
struct CellElement {
    at: Pinned,
    col: usize,
}

impl IRawElementProviderSimple_Impl for CellElement_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(OPTIONS)
    }
    fn GetPatternProvider(&self, id: UIA_PATTERN_ID) -> Result<IUnknown> {
        if id == UIA_GridItemPatternId || id == UIA_TableItemPatternId {
            let me: IRawElementProviderSimple = self.to_interface();
            return me.cast();
        }
        Err(Error::empty())
    }
    fn GetPropertyValue(&self, id: UIA_PROPERTY_ID) -> Result<VARIANT> {
        let (_, row) = self.at.resolve()?;
        let text = row.cells.get(self.col).ok_or_else(gone)?;
        Ok(match id {
            UIA_ControlTypePropertyId => var_i32(UIA_TextControlTypeId.0),
            UIA_NamePropertyId => var_str(text),
            UIA_IsOffscreenPropertyId => var_bool(row.rect.is_none()),
            _ => VARIANT::default(),
        })
    }
    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        Err(Error::empty())
    }
}

impl IRawElementProviderFragment_Impl for CellElement_Impl {
    fn Navigate(&self, dir: NavigateDirection) -> Result<IRawElementProviderFragment> {
        self.at.resolve()?;
        let cell = |col| -> IRawElementProviderSimple {
            CellElement {
                at: self.at.same(),
                col,
            }
            .into()
        };
        match dir {
            // The parent is the row of the SAME item, wherever it is now.
            NavigateDirection_Parent => frag(RowElement { at: self.at.same() }.into()),
            NavigateDirection_NextSibling if self.col + 1 < COLUMNS => frag(cell(self.col + 1)),
            NavigateDirection_PreviousSibling if self.col > 0 => frag(cell(self.col - 1)),
            _ => Err(Error::empty()),
        }
    }
    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        let [g, hi, lo] = item_id(&self.at.resolve()?.1.item);
        runtime_id(&[4, g, hi, lo, self.col as i32])
    }
    fn BoundingRectangle(&self) -> Result<UiaRect> {
        let ctx = self.at.ctx;
        let (_, row) = self.at.resolve()?;
        let cols = ctx.src.columns(ctx.hwnd).ok_or_else(gone)?;
        Ok(to_uia_rect(row.rect.and_then(|r| {
            cols.get(self.col).map(|c| RECT {
                left: c.rect.left,
                top: r.top,
                right: c.rect.right,
                bottom: r.bottom,
            })
        })))
    }
    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Ok(core::ptr::null_mut())
    }
    fn SetFocus(&self) -> Result<()> {
        let (r, _) = self.at.resolve()?;
        self.at.ctx.src.select(self.at.ctx.hwnd, Some(r));
        Ok(())
    }
    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        list_el(self.at.ctx).cast()
    }
}

impl IGridItemProvider_Impl for CellElement_Impl {
    fn Row(&self) -> Result<i32> {
        let (r, _) = self.at.resolve()?;
        Ok(i32::try_from(r).unwrap_or(i32::MAX))
    }
    fn Column(&self) -> Result<i32> {
        Ok(self.col as i32)
    }
    fn RowSpan(&self) -> Result<i32> {
        Ok(1)
    }
    fn ColumnSpan(&self) -> Result<i32> {
        Ok(1)
    }
    fn ContainingGrid(&self) -> Result<IRawElementProviderSimple> {
        Ok(list_el(self.at.ctx))
    }
}

impl ITableItemProvider_Impl for CellElement_Impl {
    fn GetRowHeaderItems(&self) -> Result<*mut SAFEARRAY> {
        provider_array(&[])
    }
    fn GetColumnHeaderItems(&self) -> Result<*mut SAFEARRAY> {
        provider_array(&[header_item_el(self.at.ctx, self.col)])
    }
}

// ---------------------------------------------------------------------------------------------
// Window plumbing and events

/// The list provider for one window, kept by the pane so `WM_GETOBJECT` always returns the same
/// object. Dropping it disconnects it from UIA clients.
pub struct UiaRoot {
    root: IRawElementProviderSimple,
}

impl UiaRoot {
    pub fn new(hwnd: HWND, src: &'static dyn UiaListSource) -> Self {
        Self {
            root: list_el(Ctx {
                hwnd: hwnd.0 as isize,
                src,
            }),
        }
    }

    /// A reference to hand to `WM_GETOBJECT` / events without keeping app state borrowed.
    pub fn handle(&self) -> UiaRootRef {
        UiaRootRef(self.root.clone())
    }
}

/// Cloned reference to a list provider (does not disconnect on drop).
#[derive(Clone)]
pub struct UiaRootRef(IRawElementProviderSimple);

impl UiaRootRef {
    /// Answers `WM_GETOBJECT`. Call with no app state borrowed: UIA may call back synchronously.
    pub fn answer_get_object(&self, hwnd: HWND, wp: WPARAM, lp: LPARAM) -> LRESULT {
        // SAFETY: standard `WM_GETOBJECT` reply for our own window with a live provider.
        unsafe { UiaReturnRawElementProvider(hwnd, wp, lp, &self.0) }
    }

    /// Tells clients the rows changed (new folder, reload, sort). Cheap no-op without clients.
    pub fn raise_children_invalidated(&self) {
        if clients_listening() {
            let mut id = [0i32; 0];
            // SAFETY: valid provider; an empty runtime id is allowed for the root.
            let _ = unsafe {
                UiaRaiseStructureChangedEvent(
                    &self.0,
                    StructureChangeType_ChildrenInvalidated,
                    id.as_mut_ptr(),
                    0,
                )
            };
        }
    }

    /// Queries this provider's `IRawElementProviderFragmentRoot::GetFocus()` directly and returns
    /// the focused child's `UIA_NamePropertyId`, independent of the desktop's foreground window.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn focused_child_name(&self) -> Option<String> {
        let root: IRawElementProviderFragmentRoot = self.0.cast().ok()?;
        // SAFETY: calling our own live COM provider on its owning STA thread.
        unsafe {
            let frag = root.GetFocus().ok()?;
            let simple: IRawElementProviderSimple = frag.cast().ok()?;
            let var = simple.GetPropertyValue(UIA_NamePropertyId).ok()?;
            let inner = &*var.Anonymous.Anonymous;
            if inner.vt == VT_BSTR {
                Some(String::from_utf16_lossy(&inner.Anonymous.bstrVal))
            } else {
                None
            }
        }
    }
}

impl Drop for UiaRoot {
    fn drop(&mut self) {
        // SAFETY: disconnecting our own provider so clients drop their references.
        let _ = unsafe { UiaDisconnectProvider(&self.root) };
    }
}

/// True if any UIA client (for example Narrator) is listening for events.
pub fn clients_listening() -> bool {
    // SAFETY: no preconditions.
    unsafe { UiaClientsAreListening() }.as_bool()
}

/// Announces that `row` of list `hwnd` is now selected (and focused, if the list has keyboard
/// focus). No-op without clients.
pub fn raise_row_selected(hwnd: HWND, src: &'static dyn UiaListSource, row: usize, focused: bool) {
    if !clients_listening() {
        return;
    }
    let el = row_el(
        Ctx {
            hwnd: hwnd.0 as isize,
            src,
        },
        row,
    );
    // SAFETY: valid provider for an existing row.
    unsafe {
        let _ = UiaRaiseAutomationEvent(&el, UIA_SelectionItem_ElementSelectedEventId);
        if focused {
            let _ = UiaRaiseAutomationEvent(&el, UIA_AutomationFocusChangedEventId);
        }
    }
}

/// Releases UIA's hold on `hwnd` (call on `WM_DESTROY`).
pub fn release_window(hwnd: HWND) {
    // SAFETY: documented cleanup call: null provider with wParam/lParam 0.
    let _ = unsafe {
        UiaReturnRawElementProvider(
            hwnd,
            WPARAM(0),
            LPARAM(0),
            None::<&IRawElementProviderSimple>,
        )
    };
}

/// Disconnects every provider of this process (call once at shutdown).
pub fn disconnect_all() {
    // SAFETY: no preconditions.
    let _ = unsafe { UiaDisconnectAllProviders() };
}

/// `lParam` value of `WM_GETOBJECT` that asks for a UIA provider.
pub const ROOT_OBJECT_ID: i32 = UiaRootObjectId;

#[cfg(test)]
mod tests {
    use super::*;

    /// If filling fails after a COM reference was stored, the array is destroyed and that
    /// reference released (no leak); nothing is handed to the caller.
    #[test]
    fn failed_fill_destroys_the_array_and_releases_its_references() {
        // COM init moves the debug live counters other tests compare: hold their lock.
        let _guard = crate::tests::COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = crate::ComInit::sta().unwrap();
        // SAFETY: test-only COM object and raw refcount probes on a live interface.
        unsafe {
            let obj: IUnknown = windows::Win32::System::Com::CreateBindCtx(0)
                .unwrap()
                .cast()
                .unwrap();
            let refs = |u: &IUnknown| {
                (u.vtable().AddRef)(u.as_raw());
                (u.vtable().Release)(u.as_raw())
            };
            let before = refs(&obj);
            let res = filled(SafeArrayCreateVector(VT_UNKNOWN, 0, 2), |sa| {
                SafeArrayPutElement(sa, &0, obj.as_raw())?;
                assert_eq!(refs(&obj), before + 1, "the array holds a reference");
                Err(Error::from_hresult(windows::Win32::Foundation::E_FAIL))
            });
            assert!(res.is_err());
            assert_eq!(refs(&obj), before, "destroying the array released it");
        }
    }

    /// Direct provider test for `ISelectionItemProvider::RemoveFromSelection`:
    /// - Calling it on an unselected row leaves the other selected row intact (including after a
    ///   reorder moves another item into the old row index).
    /// - Calling it on the selected row clears the selection.
    /// - Calling it after the item disappears returns `UIA_E_ELEMENTNOTAVAILABLE`.
    #[test]
    fn remove_from_selection_only_clears_matching_pinned_item() {
        use std::sync::{Mutex, OnceLock};

        struct MockState {
            generation: u64,
            names: Vec<Vec<u16>>,
            selected: Option<usize>,
            has_focus: bool,
        }
        struct MockSource;

        static MOCK: OnceLock<Mutex<MockState>> = OnceLock::new();
        fn state() -> &'static Mutex<MockState> {
            MOCK.get_or_init(|| {
                Mutex::new(MockState {
                    generation: 1,
                    names: vec![wide("alpha.txt"), wide("beta.txt")],
                    selected: Some(1),
                    has_focus: true,
                })
            })
        }

        impl UiaListSource for MockSource {
            fn list(&self, _hwnd: isize) -> Option<UiaList> {
                let s = state().lock().unwrap();
                Some(UiaList {
                    name: wide("mock"),
                    rows: s.names.len(),
                    selected: s.selected,
                    has_focus: s.has_focus,
                })
            }
            fn row(&self, _hwnd: isize, row: usize) -> Option<UiaRow> {
                let s = state().lock().unwrap();
                let name = s.names.get(row)?.clone();
                Some(UiaRow {
                    item: UiaItem {
                        generation: s.generation,
                        name: name.clone(),
                    },
                    name: name.clone(),
                    cells: [name, Vec::new(), Vec::new(), Vec::new()],
                    selected: s.selected == Some(row),
                    rect: None,
                })
            }
            fn row_of_item(&self, _hwnd: isize, item: &UiaItem) -> Option<usize> {
                let s = state().lock().unwrap();
                if s.generation != item.generation {
                    return None;
                }
                s.names.iter().position(|n| n == &item.name)
            }
            fn columns(&self, _hwnd: isize) -> Option<[UiaColumn; COLUMNS]> {
                None
            }
            fn hit_test(&self, _hwnd: isize, _x: i32, _y: i32) -> Option<UiaHit> {
                None
            }
            fn select(&self, _hwnd: isize, row: Option<usize>) {
                state().lock().unwrap().selected = row;
            }
            fn invoke(&self, _hwnd: isize, _row: usize, _item: UiaItem) -> bool {
                true
            }
            fn scroll_into_view(&self, _hwnd: isize, _row: usize) {}
            fn sort(&self, _hwnd: isize, _column: usize) {}
            fn focus(&self, _hwnd: isize) {}
        }

        static SRC: MockSource = MockSource;
        {
            let mut s = state().lock().unwrap();
            s.generation = 1;
            s.names = vec![wide("alpha.txt"), wide("beta.txt")];
            s.selected = Some(1); // beta.txt selected
            s.has_focus = true;
        }
        let ctx = Ctx { hwnd: 1, src: &SRC };
        let list_simple = list_el(ctx);
        let list_root: IRawElementProviderFragmentRoot = list_simple.cast().unwrap();
        let alpha_simple = row_el(ctx, 0);
        let beta_simple = row_el(ctx, 1);
        let alpha_sel: ISelectionItemProvider = alpha_simple.cast().unwrap();
        let beta_sel: ISelectionItemProvider = beta_simple.cast().unwrap();
        let prop_bool = |el: &IRawElementProviderSimple, id| -> bool {
            // SAFETY: direct COM property read on our in-process provider.
            unsafe {
                let v = el.GetPropertyValue(id).unwrap();
                let inner = &*v.Anonymous.Anonymous;
                assert_eq!(inner.vt, VT_BOOL);
                inner.Anonymous.boolVal.as_bool()
            }
        };
        let focused_name = || -> Option<String> {
            // SAFETY: direct COM GetFocus + Name read on our in-process provider.
            unsafe {
                let frag = list_root.GetFocus().ok()?;
                let simple: IRawElementProviderSimple = frag.cast().ok()?;
                let v = simple.GetPropertyValue(UIA_NamePropertyId).ok()?;
                let inner = &*v.Anonymous.Anonymous;
                (inner.vt == VT_BSTR).then(|| String::from_utf16_lossy(&inner.Anonymous.bstrVal))
            }
        };

        // SAFETY: Direct COM provider calls on our in-process `RowElement` and `ListElement`.
        unsafe {
            // Focus properties follow `has_focus` and `selected`.
            assert_eq!(focused_name().as_deref(), Some("beta.txt"));
            assert!(!prop_bool(&list_simple, UIA_HasKeyboardFocusPropertyId));
            assert!(!prop_bool(&alpha_simple, UIA_HasKeyboardFocusPropertyId));
            assert!(prop_bool(&beta_simple, UIA_HasKeyboardFocusPropertyId));
            state().lock().unwrap().has_focus = false;
            assert!(!prop_bool(&beta_simple, UIA_HasKeyboardFocusPropertyId));
            state().lock().unwrap().has_focus = true;

            // Removing selection from unselected alpha leaves beta selected.
            alpha_sel.RemoveFromSelection().unwrap();
            assert_eq!(state().lock().unwrap().selected, Some(1));

            // Reorder: beta moves to row 0 (selected), alpha moves to row 1 (unselected).
            {
                let mut s = state().lock().unwrap();
                s.names.swap(0, 1);
                s.selected = Some(0);
            }
            // Old alpha provider (originally created at row 0!) resolves to alpha at row 1, so it
            // MUST NOT deselect beta now sitting at row 0.
            alpha_sel.RemoveFromSelection().unwrap();
            assert_eq!(state().lock().unwrap().selected, Some(0));

            // Old beta provider follows beta to row 0 and clears its selection; focus returns to list.
            beta_sel.RemoveFromSelection().unwrap();
            assert_eq!(state().lock().unwrap().selected, None);
            assert_eq!(focused_name(), None);
            assert!(prop_bool(&list_simple, UIA_HasKeyboardFocusPropertyId));

            // After load generation changes, RemoveFromSelection reports element not available.
            state().lock().unwrap().generation = 2;
            let err = beta_sel.RemoveFromSelection().unwrap_err();
            assert_eq!(err.code().0, UIA_E_ELEMENTNOTAVAILABLE as i32);
        }
    }
}

//! Plain Win32 window, 4 panes x 10,000-row custom-drawn virtualized list.
//! Default renderer: Direct2D + DirectWrite (hardware HwndRenderTarget). `--d2d-sw`: Direct2D software
//! render target. `--gdi`: GDI double-buffered ExtTextOutW, full repaint per frame. `--gdi --blit`: GDI
//! that scrolls by blitting the back buffer and repaints only the newly exposed strip. `--listview`:
//! four system virtual ListView controls (LVS_OWNERDATA), text supplied on demand.
#![windows_subsystem = "windows"]
use common::*;
use std::cell::RefCell;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const COLS: [(f32, f32); 3] = [(4.0, 420.0), (430.0, 110.0), (545.0, 240.0)]; // x, width within a pane

struct D2d {
    rt: ID2D1HwndRenderTarget,
    text: IDWriteTextFormat,
    fg: ID2D1SolidColorBrush,
    sel: ID2D1SolidColorBrush,
    line: ID2D1SolidColorBrush,
}

struct Gdi {
    mem: HDC,
    bmp: HBITMAP,
    font: HFONT,
    sel: HBRUSH,
    line: HBRUSH,
}

impl Drop for Gdi {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.mem);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteObject(self.font.into());
            let _ = DeleteObject(self.sel.into());
            let _ = DeleteObject(self.line.into());
        }
    }
}

enum Renderer {
    D2d(D2d),
    Gdi(Gdi),
    /// Child controls; destroyed with the parent window.
    List(Vec<HWND>),
}

struct App {
    panes: Vec<Vec<Row>>,
    bench: Bench,
    r: Renderer,
    /// UTF-16 copies of the visible strings are made per frame; real code would cache layouts.
    buf: Vec<u16>,
    blit: bool,
    /// Software D2D does not wait for vsync; pace it like GDI.
    sw: bool,
    last_off: Option<f32>,
}

thread_local!(static APP: RefCell<Option<App>> = const { RefCell::new(None) });

fn pane_rect(i: usize, w: f32, h: f32) -> (f32, f32, f32, f32) {
    let (pw, ph) = (w / 2.0, h / 2.0);
    let (x, y) = ((i % 2) as f32 * pw, (i / 2) as f32 * ph);
    (x, y, pw, ph)
}

fn color(r: f32, g: f32, b: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a: 1.0 }
}

impl App {
    fn new(hwnd: HWND, gdi: bool, sw: bool, blit: bool, list: bool) -> Result<App> {
        let r = unsafe {
            if list {
                Renderer::List(
                    (0..PANES)
                        .map(|p| create_list(hwnd, p))
                        .collect::<Result<_>>()?,
                )
            } else if gdi {
                let wdc = GetDC(Some(hwnd));
                let mem = CreateCompatibleDC(Some(wdc));
                let bmp = CreateCompatibleBitmap(wdc, WIDTH as i32, HEIGHT as i32);
                ReleaseDC(Some(hwnd), wdc);
                SelectObject(mem, bmp.into());
                let font = CreateFontW(
                    -13,
                    0,
                    0,
                    0,
                    400,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    0,
                    w!("Segoe UI"),
                );
                SelectObject(mem, font.into());
                SetBkMode(mem, TRANSPARENT);
                Renderer::Gdi(Gdi {
                    mem,
                    bmp,
                    font,
                    sel: CreateSolidBrush(COLORREF(0x00F7E5CC)),
                    line: CreateSolidBrush(COLORREF(0x00B0B0B0)),
                })
            } else {
                let f: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
                let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
                let rt = f.CreateHwndRenderTarget(
                    &D2D1_RENDER_TARGET_PROPERTIES {
                        r#type: if sw {
                            D2D1_RENDER_TARGET_TYPE_SOFTWARE
                        } else {
                            D2D1_RENDER_TARGET_TYPE_DEFAULT
                        },
                        ..Default::default()
                    },
                    &D2D1_HWND_RENDER_TARGET_PROPERTIES {
                        hwnd,
                        pixelSize: D2D_SIZE_U {
                            width: WIDTH,
                            height: HEIGHT,
                        },
                        presentOptions: D2D1_PRESENT_OPTIONS_NONE,
                    },
                )?;
                let text = dw.CreateTextFormat(
                    w!("Segoe UI"),
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    13.0,
                    w!("ko-kr"),
                )?;
                text.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                Renderer::D2d(D2d {
                    fg: rt.CreateSolidColorBrush(&color(0.1, 0.1, 0.1), None)?,
                    sel: rt.CreateSolidColorBrush(&color(0.8, 0.9, 0.97), None)?,
                    line: rt.CreateSolidColorBrush(&color(0.7, 0.7, 0.7), None)?,
                    rt,
                    text,
                })
            }
        };
        Ok(App {
            panes: panes(),
            bench: Bench::from_args(),
            r,
            buf: Vec::new(),
            blit,
            sw,
            last_off: None,
        })
    }

    /// Calls `cell(x, y, w, text, clip)` and `bar(x, y, w, h, selected)` for every visible piece.
    /// `clip` is the pane's (top, bottom); rows at the pane edges are partially visible.
    fn layout(
        &self,
        mut cell: impl FnMut(f32, f32, f32, &str, (f32, f32)),
        mut bar: impl FnMut(f32, f32, f32, f32, bool),
    ) {
        let off = self.bench.scroll_offset();
        for (p, rows) in self.panes.iter().enumerate() {
            let (px, py, pw, ph) = pane_rect(p, WIDTH as f32, HEIGHT as f32);
            let clip = (py, py + ph - 1.0);
            bar(px + pw - 1.0, py, 1.0, ph, false);
            bar(px, py + ph - 1.0, pw, 1.0, false);
            let first = (off / ROW_H) as usize;
            let visible = (ph / ROW_H) as usize + 2;
            for (i, r) in rows.iter().enumerate().skip(first).take(visible) {
                let y = py + i as f32 * ROW_H - off;
                if y >= clip.1 {
                    break;
                }
                if i % 10 == 3 {
                    let (t, b) = (y.max(clip.0), (y + ROW_H).min(clip.1));
                    bar(px, t, pw - 1.0, b - t, true);
                }
                for ((x, w), t) in COLS.iter().zip([&r.name, &r.size, &r.modified]) {
                    cell(px + x, y, *w, t, clip);
                }
            }
        }
    }

    fn paint(&mut self, hwnd: HWND) {
        if let Renderer::List(_) = self.r {
            let mut ps = PAINTSTRUCT::default();
            unsafe {
                BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
            }
            return; // children paint themselves; frames are counted in the message loop
        }
        let mut buf = std::mem::take(&mut self.buf);
        unsafe {
            match &self.r {
                Renderer::List(_) => unreachable!(),
                Renderer::D2d(d) => {
                    let mut ps = PAINTSTRUCT::default();
                    BeginPaint(hwnd, &mut ps);
                    d.rt.BeginDraw();
                    d.rt.Clear(Some(&color(1.0, 1.0, 1.0)));
                    let mut cells = Vec::new();
                    self.layout(
                        |x, y, w, t, c| cells.push((x, y, w, t.to_owned(), c)),
                        |x, y, w, h, s| {
                            d.rt.FillRectangle(
                                &D2D_RECT_F {
                                    left: x,
                                    top: y,
                                    right: x + w,
                                    bottom: y + h,
                                },
                                if s { &d.sel } else { &d.line },
                            )
                        },
                    );
                    for (x, y, w, t, (top, bottom)) in cells {
                        buf.clear();
                        buf.extend(t.encode_utf16());
                        let edge = y < top || y + ROW_H > bottom;
                        if edge {
                            d.rt.PushAxisAlignedClip(
                                &D2D_RECT_F {
                                    left: x,
                                    top,
                                    right: x + w,
                                    bottom,
                                },
                                D2D1_ANTIALIAS_MODE_ALIASED,
                            );
                        }
                        let rc = D2D_RECT_F {
                            left: x,
                            top: y + 2.0,
                            right: x + w,
                            bottom: y + ROW_H,
                        };
                        d.rt.DrawText(
                            &buf,
                            &d.text,
                            &rc,
                            &d.fg,
                            D2D1_DRAW_TEXT_OPTIONS_CLIP,
                            DWRITE_MEASURING_MODE_NATURAL,
                        );
                        if edge {
                            d.rt.PopAxisAlignedClip();
                        }
                    }
                    let _ = d.rt.EndDraw(None, None);
                    let _ = EndPaint(hwnd, &ps);
                    if self.sw && self.bench.animating() {
                        let _ = DwmFlush();
                    }
                }
                Renderer::Gdi(g) => {
                    let mut ps = PAINTSTRUCT::default();
                    let hdc = BeginPaint(hwnd, &mut ps);
                    let off = self.bench.scroll_offset();
                    let delta = self.last_off.map_or(0, |l| (off - l) as i32);
                    // Exposed strips: the whole window, or (blit mode) the bottom `delta` px of each pane.
                    let mut strips = vec![RECT {
                        left: 0,
                        top: 0,
                        right: WIDTH as i32,
                        bottom: HEIGHT as i32,
                    }];
                    let rgn = if self.blit && delta > 0 && delta < 100 {
                        strips.clear();
                        let rgn = CreateRectRgn(0, 0, 0, 0);
                        for p in 0..PANES {
                            let (px, py, pw, ph) = pane_rect(p, WIDTH as f32, HEIGHT as f32);
                            let (px, py, pw, ph) =
                                (px as i32, py as i32, pw as i32 - 1, ph as i32 - 1);
                            let _ = BitBlt(
                                g.mem,
                                px,
                                py,
                                pw,
                                ph - delta,
                                Some(g.mem),
                                px,
                                py + delta,
                                SRCCOPY,
                            );
                            let r = RECT {
                                left: px,
                                top: py + ph - delta,
                                right: px + pw,
                                bottom: py + ph,
                            };
                            let part = CreateRectRgnIndirect(&r);
                            CombineRgn(Some(rgn), Some(rgn), Some(part), RGN_OR);
                            let _ = DeleteObject(part.into());
                            strips.push(r);
                        }
                        SelectClipRgn(g.mem, Some(rgn));
                        Some(rgn)
                    } else {
                        None
                    };
                    let hit = |x: f32, y: f32, w: f32, h: f32| {
                        strips.iter().any(|r| {
                            x < r.right as f32
                                && x + w > r.left as f32
                                && y < r.bottom as f32
                                && y + h > r.top as f32
                        })
                    };
                    for r in &strips {
                        FillRect(g.mem, r, HBRUSH(GetStockObject(WHITE_BRUSH).0));
                    }
                    let mut cells = Vec::new();
                    self.layout(
                        |x, y, w, t, c| {
                            if hit(x, y, w, ROW_H) {
                                cells.push((x, y, w, t.to_owned(), c))
                            }
                        },
                        |x, y, w, h, s| {
                            let rc = RECT {
                                left: x as i32,
                                top: y as i32,
                                right: (x + w) as i32,
                                bottom: (y + h) as i32,
                            };
                            FillRect(g.mem, &rc, if s { g.sel } else { g.line });
                        },
                    );
                    for (x, y, w, t, (top, bottom)) in cells {
                        buf.clear();
                        buf.extend(t.encode_utf16());
                        let rc = RECT {
                            left: x as i32,
                            top: y.max(top) as i32,
                            right: (x + w) as i32,
                            bottom: (y + ROW_H).min(bottom) as i32,
                        };
                        let _ = ExtTextOutW(
                            g.mem,
                            x as i32,
                            y as i32 + 2,
                            ETO_CLIPPED,
                            Some(&rc),
                            PCWSTR(buf.as_ptr()),
                            buf.len() as u32,
                            None,
                        );
                    }
                    if let Some(rgn) = rgn {
                        SelectClipRgn(g.mem, None);
                        let _ = DeleteObject(rgn.into());
                    }
                    self.last_off = Some(off);
                    let _ = BitBlt(
                        hdc,
                        0,
                        0,
                        WIDTH as i32,
                        HEIGHT as i32,
                        Some(g.mem),
                        0,
                        0,
                        SRCCOPY,
                    );
                    let _ = EndPaint(hwnd, &ps);
                    if self.bench.animating() {
                        let _ = DwmFlush(); // GDI has no vsync; pace to the compositor
                    }
                }
            }
        }
        self.buf = buf;
        self.bench.after_frame();
        if self.bench.animating() {
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            APP.with_borrow_mut(|a| a.as_mut().map(|a| a.paint(hwnd)));
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_NOTIFY if lp.0 != 0 => {
            // Read only the common header first; cast to the larger struct only once the
            // sender is one of our list controls and the code says which struct it is.
            let hdr = unsafe { &*(lp.0 as *const NMHDR) };
            if hdr.code == LVN_GETDISPINFOW {
                APP.with_borrow(|a| {
                    let Some(a) = a else { return };
                    let Renderer::List(lists) = &a.r else { return };
                    let Some(p) = lists.iter().position(|&h| h == hdr.hwndFrom) else {
                        return;
                    };
                    let di = unsafe { &mut *(lp.0 as *mut NMLVDISPINFOW) };
                    let item = &mut di.item;
                    if item.mask.0 & LVIF_TEXT.0 == 0
                        || item.pszText.is_null()
                        || item.cchTextMax <= 0
                    {
                        return;
                    }
                    let Some(r) = usize::try_from(item.iItem)
                        .ok()
                        .and_then(|i| a.panes[p].get(i))
                    else {
                        return;
                    };
                    let Some(t) = usize::try_from(item.iSubItem)
                        .ok()
                        .and_then(|c| [&r.name, &r.size, &r.modified].get(c).copied())
                    else {
                        return;
                    };
                    let dst = unsafe {
                        std::slice::from_raw_parts_mut(item.pszText.0, item.cchTextMax as usize)
                    };
                    let max = dst.len() - 1; // keep room for the terminator
                    let mut n = 0;
                    for (d, c) in dst.iter_mut().zip(t.encode_utf16()).take(max) {
                        *d = c;
                        n += 1;
                    }
                    dst[n] = 0;
                });
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            APP.with_borrow_mut(|a| a.take()); // release COM/GDI objects before the window goes
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

unsafe fn create_list(parent: HWND, p: usize) -> Result<HWND> {
    let (x, y, w, h) = pane_rect(p, WIDTH as f32, HEIGHT as f32);
    unsafe {
        let lv = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            WC_LISTVIEWW,
            None,
            WS_CHILD
                | WS_VISIBLE
                | WS_BORDER
                | WINDOW_STYLE(LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS),
            x as i32,
            y as i32,
            w as i32,
            h as i32,
            Some(parent),
            Some(HMENU(p as _)),
            None,
            None,
        )?;
        SendMessageW(
            lv,
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            None,
            Some(LPARAM(
                (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as isize,
            )),
        );
        let _ = SetWindowTheme(lv, w!("Explorer"), None);
        for (i, (name, cx)) in [("Name", 420), ("Size", 110), ("Modified", 240)]
            .into_iter()
            .enumerate()
        {
            let mut t: Vec<u16> = name.encode_utf16().chain([0]).collect();
            let col = LVCOLUMNW {
                mask: LVCF_TEXT | LVCF_WIDTH | LVCF_SUBITEM,
                cx,
                pszText: PWSTR(t.as_mut_ptr()),
                iSubItem: i as i32,
                ..Default::default()
            };
            SendMessageW(
                lv,
                LVM_INSERTCOLUMNW,
                Some(WPARAM(i)),
                Some(LPARAM(&col as *const _ as isize)),
            );
        }
        SendMessageW(lv, LVM_SETITEMCOUNT, Some(WPARAM(ROWS)), None);
        Ok(lv)
    }
}

fn main() -> Result<()> {
    let flag = |f: &str| std::env::args().any(|a| a == f);
    let gdi = flag("--gdi");
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let inst = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("ui_bench_win32"),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let style = WS_OVERLAPPEDWINDOW;
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: WIDTH as i32,
            bottom: HEIGHT as i32,
        };
        AdjustWindowRect(&mut rc, style, false)?;
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("ui_bench_win32"),
            w!("ui-bench win32"),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            rc.right - rc.left,
            rc.bottom - rc.top,
            None,
            None,
            Some(inst.into()),
            None,
        )?;
        let list = flag("--listview");
        let app = App::new(hwnd, gdi, flag("--d2d-sw"), flag("--blit"), list)?;
        APP.with_borrow_mut(|a| *a = Some(app));
        let _ = ShowWindow(hwnd, SW_SHOW);
        let mut msg = MSG::default();
        if !list {
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            return Ok(());
        }
        // ListView: paint synchronously, count a frame, and in scroll mode scroll one row per frame.
        // No APP borrow may be held across these calls: they re-enter wndproc for LVN_GETDISPINFOW.
        let lists = APP.with_borrow(|a| match &a.as_ref().unwrap().r {
            Renderer::List(l) => l.clone(),
            _ => unreachable!(),
        });
        let frame = |pace: bool| {
            let _ = RedrawWindow(Some(hwnd), None, None, RDW_UPDATENOW | RDW_ALLCHILDREN);
            if pace {
                let _ = DwmFlush();
            }
            APP.with_borrow_mut(|a| a.as_mut().unwrap().bench.after_frame());
        };
        frame(false); // Bench::after_frame flushes the compositor itself on the first frame
        loop {
            let animating = APP.with_borrow(|a| a.as_ref().is_some_and(|a| a.bench.animating()));
            if animating {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        return Ok(());
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                for &lv in &lists {
                    SendMessageW(lv, LVM_SCROLL, None, Some(LPARAM(ROW_H as isize)));
                }
                frame(true);
            } else if GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            } else {
                return Ok(());
            }
        }
    }
}

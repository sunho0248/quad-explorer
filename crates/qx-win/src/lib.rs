//! RAII wrappers for Win32/GDI/USER/COM handles, debug live counters, and small safe Win32 helpers.
//!
//! This is the only crate in the workspace allowed to own raw Win32 handles or invoke raw
//! release APIs (`CloseHandle`, `DeleteObject`, `DeleteDC`, `ReleaseDC`, `DestroyWindow`, etc.).

pub mod com;
pub mod counters;
pub mod fs;
pub mod gdi;
pub mod handle;
pub mod metrics;
pub mod thread;
pub mod user;

use std::fmt;

pub use com::{ComInit, Pidl};
pub use counters::LiveCounters;
pub use gdi::{
    BackBuffer, Bitmap, Brush, ClipGuard, Font, GdiObj, MemDc, PaintDc, Pen, Region, SavedDc,
    Selected, WindowDc,
};
pub use handle::{FindHandle, WinHandle};
pub use thread::OwnedThread;
pub use user::{Icon, Menu, OwnedWindow, SharedCursor, TimerGuard};

/// A Win32 error code returned by `GetLastError` or an HRESULT-mapped call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinError(pub u32);

impl WinError {
    pub fn last() -> Self {
        // SAFETY: `GetLastError` reads thread-local last error state with no preconditions.
        let err = unsafe { windows::Win32::Foundation::GetLastError() };
        Self(err.0)
    }

    pub fn from_windows(err: &windows::core::Error) -> Self {
        let hr = err.code().0 as u32;
        if (hr & 0xFFFF_0000) == 0x8007_0000 {
            Self(hr & 0xFFFF)
        } else {
            Self(hr)
        }
    }

    pub fn code(self) -> u32 {
        self.0
    }
}

impl fmt::Display for WinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Win32 error {}", self.0)
    }
}

impl std::error::Error for WinError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use windows::Win32::Foundation::RECT;

    /// Serializes tests that assert process-wide debug resource counters return to baseline.
    static COUNTER_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn gdi_wrappers_return_counters_to_baseline() {
        let _guard = COUNTER_LOCK.lock().unwrap();
        let before = LiveCounters::snapshot();

        {
            let face: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
            let font = Font::create_ui(13, 400, &face).unwrap();
            let brush = Brush::solid(gdi::rgb(255, 255, 255)).unwrap();
            let pen = Pen::solid(1, gdi::rgb(180, 180, 180)).unwrap();
            let region = Region::from_rect(RECT {
                left: 0,
                top: 0,
                right: 100,
                bottom: 50,
            })
            .unwrap();
            let mut bb = BackBuffer::new(None, 200, 100).unwrap();
            bb.resize(None, 320, 240).unwrap();

            {
                let dc = bb.dc();
                let _f = dc.select(&font);
                let _b = dc.select(&brush);
                let _p = dc.select(&pen);
                let _c = dc.clip_region(&region);
                let _s = dc.save();
                dc.fill_rect(
                    RECT {
                        left: 0,
                        top: 0,
                        right: 320,
                        bottom: 240,
                    },
                    &brush,
                );
            }

            #[cfg(debug_assertions)]
            {
                let mid = LiveCounters::snapshot();
                assert_eq!(mid.fonts, before.fonts + 1);
                assert_eq!(mid.brushes, before.brushes + 1);
                assert_eq!(mid.pens, before.pens + 1);
                assert_eq!(mid.regions, before.regions + 1);
                assert_eq!(mid.bitmaps, before.bitmaps + 1);
                assert_eq!(mid.mem_dcs, before.mem_dcs + 1);
                assert_eq!(mid.window_dcs, before.window_dcs);
            }
        }

        let after = LiveCounters::snapshot();
        assert_eq!(after, before);
    }

    #[test]
    fn handles_menus_com_and_threads_return_to_baseline() {
        let _guard = COUNTER_LOCK.lock().unwrap();
        let before = LiveCounters::snapshot();

        {
            let h = WinHandle::open_current_thread().unwrap();
            let _ = h.cancel_synchronous_io();

            let mut bar = Menu::new_bar().unwrap();
            let mut sub = Menu::new_popup().unwrap();
            let item: Vec<u16> = "Exit\0".encode_utf16().collect();
            let label: Vec<u16> = "File\0".encode_utf16().collect();
            sub.append_string(1, &item).unwrap();
            bar.append_popup(sub, &label).unwrap();

            let worker = OwnedThread::spawn("qx-win-test", || {
                let _com = ComInit::sta().unwrap();
                42u32
            })
            .unwrap();
            assert_eq!(worker.join().unwrap(), 42);

            #[cfg(debug_assertions)]
            {
                let mid = LiveCounters::snapshot();
                assert_eq!(mid.win_handles, before.win_handles + 1);
                assert_eq!(mid.menus, before.menus + 2);
                assert_eq!(mid.threads, before.threads);
                assert_eq!(mid.com_inits, before.com_inits);
            }
        }

        let after = LiveCounters::snapshot();
        assert_eq!(after, before);
    }

    extern "system" fn test_wndproc(
        hwnd: windows::Win32::Foundation::HWND,
        msg: u32,
        wp: windows::Win32::Foundation::WPARAM,
        lp: windows::Win32::Foundation::LPARAM,
    ) -> windows::Win32::Foundation::LRESULT {
        // SAFETY: Standard Win32 default message processing.
        unsafe { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wp, lp) }
    }

    #[test]
    fn owned_window_create_and_drop_returns_to_baseline() {
        let _guard = COUNTER_LOCK.lock().unwrap();
        let before = LiveCounters::snapshot();

        let class_name: Vec<u16> = "QxWinUnitTestClass\0".encode_utf16().collect();
        let title: Vec<u16> = "Test\0".encode_utf16().collect();
        let cursor = SharedCursor::arrow().unwrap();
        user::register_window_class(
            &class_name,
            Some(test_wndproc),
            windows::Win32::UI::WindowsAndMessaging::WNDCLASS_STYLES::default(),
            cursor,
        )
        .unwrap();

        for _ in 0..50 {
            let mut win = OwnedWindow::create(&user::WindowSpec {
                ex_style: Default::default(),
                class_name_nul: &class_name,
                title_nul: &title,
                style: windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW,
                x: 0,
                y: 0,
                width: 200,
                height: 150,
                parent: None,
                child_id: None,
                create_param: None,
            })
            .unwrap();
            let menu = Menu::new_bar().unwrap();
            win.set_menu(menu).unwrap();
            let _timer = TimerGuard::start(win.hwnd(), 1, 1000).unwrap();
            let _bb = BackBuffer::new(Some(win.hwnd()), 200, 150).unwrap();
        }

        let after = LiveCounters::snapshot();
        assert_eq!(after, before);
    }
}

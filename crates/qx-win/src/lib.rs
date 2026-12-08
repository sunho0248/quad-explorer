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
pub mod wide;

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
pub use wide::{WideCStr, WideCString};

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
            let face = WideCString::new("Segoe UI").unwrap();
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
            let item = WideCString::new("Exit").unwrap();
            let label = WideCString::new("File").unwrap();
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

        let class_name = WideCString::new("QxWinUnitTestClass").unwrap();
        let title = WideCString::new("Test").unwrap();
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
                class_name: &class_name,
                title: &title,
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

    #[test]
    fn repeated_set_menu_destroys_detached_menus_without_user_object_leak() {
        let _guard = COUNTER_LOCK.lock().unwrap();
        let before_counters = LiveCounters::snapshot();

        let class_name = WideCString::new("QxWinMenuReplaceTestClass").unwrap();
        let title = WideCString::new("MenuReplace").unwrap();
        let cursor = SharedCursor::arrow().unwrap();
        user::register_window_class(
            &class_name,
            Some(test_wndproc),
            windows::Win32::UI::WindowsAndMessaging::WNDCLASS_STYLES::default(),
            cursor,
        )
        .unwrap();

        let mut win = OwnedWindow::create(&user::WindowSpec {
            ex_style: Default::default(),
            class_name: &class_name,
            title: &title,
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

        // Prime the first menu so OS menu subsystem initializes, then record real OS USER count.
        win.set_menu(Menu::new_bar().unwrap()).unwrap();
        let (_, user_before) = metrics::current_process_gui_counts();

        let label = WideCString::new("Item").unwrap();
        let sub_label = WideCString::new("File").unwrap();
        for _ in 0..50 {
            let mut bar = Menu::new_bar().unwrap();
            let mut sub = Menu::new_popup().unwrap();
            sub.append_string(1, &label).unwrap();
            bar.append_popup(sub, &sub_label).unwrap();
            win.set_menu(bar).unwrap();
        }

        let (_, user_after_replace) = metrics::current_process_gui_counts();
        // Replacing 50 two-level menus must not leak 100 OS USER objects (allow <= 2 for the live submenu).
        assert!(
            user_after_replace <= user_before + 2,
            "USER object leak across repeated set_menu: before={user_before}, after={user_after_replace}"
        );

        drop(win);
        let after_counters = LiveCounters::snapshot();
        assert_eq!(after_counters, before_counters);
    }

    #[test]
    fn wide_cstr_rejects_empty_unterminated_and_interior_nul() {
        let invalid = windows::Win32::Foundation::ERROR_INVALID_PARAMETER.0;
        assert_eq!(WideCStr::from_slice_with_nul(&[]), Err(WinError(invalid)));
        assert_eq!(
            WideCStr::from_slice_with_nul(&[b'A' as u16, b'B' as u16]),
            Err(WinError(invalid))
        );
        assert_eq!(
            WideCStr::from_slice_with_nul(&[b'A' as u16, 0, b'B' as u16, 0]),
            Err(WinError(invalid))
        );
        assert_eq!(WideCString::new("bad\0name"), Err(WinError(invalid)));
        assert_eq!(
            WideCString::from_utf16(&[b'C' as u16, 0, b'D' as u16]),
            Err(WinError(invalid))
        );

        // Valid NUL-terminated UTF-16 succeeds.
        let ok = WideCStr::from_slice_with_nul(&[b'O' as u16, b'K' as u16, 0]).unwrap();
        assert_eq!(ok.as_slice_without_nul(), &[b'O' as u16, b'K' as u16]);
    }

    #[test]
    fn cancel_synchronous_io_aborts_real_blocking_win32_read() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};
        use windows::Win32::Foundation::{ERROR_OPERATION_ABORTED, HANDLE};
        use windows::Win32::Storage::FileSystem::ReadFile;
        use windows::Win32::System::Pipes::CreatePipe;

        let _guard = COUNTER_LOCK.lock().unwrap();
        let before = LiveCounters::snapshot();

        {
            let (mut read_raw, mut write_raw) = (HANDLE::default(), HANDLE::default());
            // SAFETY: Valid output HANDLE pointers; immediately wrapped in `WinHandle`.
            unsafe { CreatePipe(&mut read_raw, &mut write_raw, None, 0) }.unwrap();
            let read_end = unsafe { WinHandle::from_raw(read_raw) }.unwrap();
            let _write_end = unsafe { WinHandle::from_raw(write_raw) }.unwrap();

            let (tx, rx) = mpsc::channel();
            let worker = OwnedThread::spawn("qx-cancel-io-test", move || {
                let self_thread = WinHandle::open_current_thread().unwrap();
                tx.send(self_thread).unwrap();
                let mut byte = [0u8; 1];
                let mut n = 0u32;
                // Blocks in kernel waiting on the open pipe with no writer sending bytes.
                let res =
                    unsafe { ReadFile(read_end.as_raw(), Some(&mut byte), Some(&mut n), None) };
                match res {
                    Ok(()) => Ok(n),
                    Err(e) => Err(WinError::from_windows(&e)),
                }
            })
            .unwrap();

            let worker_handle = rx.recv_timeout(Duration::from_secs(2)).unwrap();

            // Retry CancelSynchronousIo briefly until the worker enters ReadFile in the kernel.
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut cancelled = false;
            while Instant::now() < deadline {
                match worker_handle.cancel_synchronous_io() {
                    Ok(true) => {
                        cancelled = true;
                        break;
                    }
                    Ok(false) => std::thread::sleep(Duration::from_millis(2)),
                    Err(e) => panic!("CancelSynchronousIo returned unexpected error: {e}"),
                }
            }
            assert!(
                cancelled,
                "CancelSynchronousIo never observed pending ReadFile"
            );

            let read_res = worker.join().unwrap();
            assert_eq!(read_res, Err(WinError(ERROR_OPERATION_ABORTED.0)));
        }

        let after = LiveCounters::snapshot();
        assert_eq!(after, before);
    }
}

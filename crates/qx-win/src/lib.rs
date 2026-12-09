//! RAII wrappers for Win32/GDI/USER/COM handles, debug live counters, and small safe Win32 helpers.
//!
//! This is the only crate in the workspace allowed to own raw Win32 handles or invoke raw
//! release APIs (`CloseHandle`, `DeleteObject`, `DeleteDC`, `ReleaseDC`, `DestroyWindow`, etc.).

/// True when the `test-helpers` feature is enabled. Checked by the `quad-explorer` release
/// binary so non-test release builds can never link test helpers while `cargo test --release`
/// still compiles dev-dependencies cleanly.
pub const TEST_HELPERS_ENABLED: bool = cfg!(feature = "test-helpers");

pub mod com;
pub mod counters;
pub mod file_ops;
pub mod fs;
pub mod gdi;
pub mod handle;
pub mod metrics;
pub mod shell;
pub mod shell_ops;
#[cfg(any(test, feature = "test-helpers"))]
pub mod test_watchdog;
pub mod text;
pub mod thread;
pub mod uia;
pub mod user;
pub mod watch;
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
    pub(crate) static COUNTER_LOCK: Mutex<()> = Mutex::new(());

    fn lock_counters() -> std::sync::MutexGuard<'static, ()> {
        COUNTER_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn gdi_wrappers_return_counters_to_baseline() {
        let _guard = lock_counters();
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
        let _guard = lock_counters();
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
        let _guard = lock_counters();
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
        let _guard = lock_counters();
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
    fn text_nfc_normalization_matches_nfd_korean_and_case_insensitive_ascii() {
        // NFC "한글파일.txt" vs NFD decomposed Hangul (as returned by macOS NAS shares).
        let nfd_name: Vec<u16> = "\u{1112}\u{1161}\u{11AB}\u{1100}\u{1173}\u{11AF}파일.txt"
            .encode_utf16()
            .collect();
        let nfc_query = text::normalize_nfc(&"한글".encode_utf16().collect::<Vec<_>>());
        assert!(text::starts_with_ignore_case_nfc(&nfd_name, &nfc_query));

        let ascii_name: Vec<u16> = "Report_2026.xlsx".encode_utf16().collect();
        let ascii_q: Vec<u16> = "rep".encode_utf16().collect();
        assert!(text::starts_with_ignore_case_nfc(&ascii_name, &ascii_q));
        assert!(!text::starts_with_ignore_case_nfc(&ascii_name, &nfc_query));

        let a: Vec<u16> = "FileA.TXT".encode_utf16().collect();
        let b: Vec<u16> = "filea.txt".encode_utf16().collect();
        assert!(text::equals_ignore_case(&a, &b));
    }

    #[test]
    fn watch_port_enforces_pinning_on_close_and_drop_returns_counters_to_baseline() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let _guard = lock_counters();
        let before = LiveCounters::snapshot();

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("qx-watch-port-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let ext = WideCString::new(&format!("\\\\?\\{}", dir.display())).unwrap();

        {
            let mut port = watch::WatchPort::new().unwrap();
            let dir_h = fs::open_directory_for_watch(&ext).unwrap();
            port.add_watch(1, dir_h).unwrap();

            #[cfg(debug_assertions)]
            {
                let mid = LiveCounters::snapshot();
                assert_eq!(mid.watch_slots, before.watch_slots + 1);
                assert_eq!(mid.watch_pending_reads, before.watch_pending_reads + 1);
            }

            // Create a file and verify we receive a change event and slot stays re-armed.
            let _ = std::fs::File::create_new(dir.join("hello.txt")).unwrap();
            let mut saw_hello = false;
            port.poll_completions(2000, |ev| {
                if let watch::WatchPortEvent::Changes { id: 1, names } = ev
                    && names
                        .iter()
                        .any(|n| String::from_utf16_lossy(n).eq_ignore_ascii_case("hello.txt"))
                {
                    saw_hello = true;
                }
            })
            .unwrap();
            assert!(saw_hello);
            assert!(port.is_active(1));

            // Close slot 1 explicitly: remains pinned until its completion packet is dequeued.
            port.begin_close(1);
            assert_eq!(port.slot_count(), 1);
            let mut saw_closed = false;
            port.poll_completions(2000, |ev| {
                if matches!(ev, watch::WatchPortEvent::Closed { id: 1 }) {
                    saw_closed = true;
                }
            })
            .unwrap();
            assert!(saw_closed);
            assert_eq!(port.slot_count(), 0);

            // Add another watch and drop `WatchPort` directly (simulating early return / unwind)
            // while a read is still pending: `WatchPort::drop` must cancel & drain safely!
            let dir_h2 = fs::open_directory_for_watch(&ext).unwrap();
            port.add_watch(2, dir_h2).unwrap();
            drop(port);
        }

        let _ = std::fs::remove_dir_all(&dir);
        let after = LiveCounters::snapshot();
        assert_eq!(after, before);
    }

    /// Fix 2 (round 2): When two watched slots complete in ONE `GetQueuedCompletionStatusEx` batch
    /// and the callback panics on the first event, `WatchPort` must have already accounted for the
    /// second slot so `WatchPort::drop` finishes cleanly during unwinding without hanging.
    ///
    /// Both packets are crafted and queued before the poll (`add_slot_with_posted_packet`), so the
    /// single batch does not depend on file-system timing; a watchdog fails the test fast if
    /// `Drop` hangs instead of waiting for it to return.
    #[test]
    fn watch_port_callback_panic_with_two_ready_slots_drops_cleanly() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        let _guard = lock_counters();
        let before = LiveCounters::snapshot();

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir_a =
            std::env::temp_dir().join(format!("qx-wp-panic-a-{}-{nanos}", std::process::id()));
        let dir_b =
            std::env::temp_dir().join(format!("qx-wp-panic-b-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&dir_a).unwrap();
        std::fs::create_dir(&dir_b).unwrap();
        let ext_a = WideCString::new(&format!(r"\\?\{}", dir_a.display())).unwrap();
        let ext_b = WideCString::new(&format!(r"\\?\{}", dir_b.display())).unwrap();

        let batch_seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let batch_seen_c = std::sync::Arc::clone(&batch_seen);
        let watchdog = test_watchdog::Watchdog::arm(
            "WatchPort::drop after callback panic",
            Duration::from_secs(2),
        );
        let panic_res = catch_unwind(AssertUnwindSafe(|| {
            let mut port = watch::WatchPort::new().unwrap();
            let batch_counter = port.last_batch_events_counter();
            port.add_slot_with_posted_packet(1, fs::open_directory_for_watch(&ext_a).unwrap())
                .unwrap();
            port.add_slot_with_posted_packet(2, fs::open_directory_for_watch(&ext_b).unwrap())
                .unwrap();

            // Both packets are already queued: one poll dequeues both, re-arms both slots with
            // real reads, then the callback panics on the first event and `port` unwinds.
            let _ = port.poll_completions(2000, |_ev| {
                batch_seen_c.store(
                    batch_counter.load(std::sync::atomic::Ordering::Acquire),
                    std::sync::atomic::Ordering::Release,
                );
                panic!("simulated callback panic on first packet of multi-slot batch");
            });
        }));
        watchdog.disarm();

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);

        assert!(panic_res.is_err(), "expected callback panic to unwind");
        assert_eq!(
            batch_seen.load(std::sync::atomic::Ordering::Acquire),
            2,
            "both crafted packets must dequeue in one batch before the callback panics"
        );
        let after = LiveCounters::snapshot();
        assert_eq!(after, before);
    }

    #[test]
    fn stat_entry_with_name_returns_exact_on_disk_casing() {
        use std::time::{SystemTime, UNIX_EPOCH};

        // `stat_entry_with_name` opens a `FindHandle`, which moves the debug `find_handles`
        // counter other tests snapshot: hold `COUNTER_LOCK` so they cannot race.
        let _guard = lock_counters();
        let before = LiveCounters::snapshot();

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("qx-stat-case-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let f1 = dir.join("Report.txt");
        let f2 = dir.join("REPORT.txt");
        let _ = std::fs::File::create_new(&f1).unwrap();
        std::fs::rename(&f1, &f2).unwrap();

        let query = WideCString::new(&format!("\\\\?\\{}", f1.display())).unwrap();
        let res = fs::stat_entry_with_name(&query).unwrap().unwrap();
        assert_eq!(
            String::from_utf16_lossy(&res.exact_name.unwrap()),
            "REPORT.txt"
        );

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(LiveCounters::snapshot(), before);
    }

    #[test]
    fn cancel_synchronous_io_aborts_real_blocking_win32_read() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};
        use windows::Win32::Foundation::ERROR_OPERATION_ABORTED;

        let _guard = lock_counters();
        let before = LiveCounters::snapshot();

        {
            let (read_end, write_end) = handle::create_blocking_pipe().unwrap();

            let (tx, rx) = mpsc::channel();
            let worker = OwnedThread::spawn("qx-cancel-io-test", move || {
                let self_thread = WinHandle::open_current_thread().unwrap();
                tx.send(self_thread).unwrap();
                // Blocks in kernel waiting on the open pipe with no writer sending bytes.
                read_end.read_one_byte()
            })
            .unwrap();

            let worker_handle = rx.recv_timeout(Duration::from_secs(2)).unwrap();

            // Retry CancelSynchronousIo briefly until the worker enters ReadFile in the kernel.
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut cancel_res: Result<bool, WinError> = Ok(false);
            while Instant::now() < deadline {
                match worker_handle.cancel_synchronous_io() {
                    Ok(true) => {
                        cancel_res = Ok(true);
                        break;
                    }
                    Ok(false) => std::thread::sleep(Duration::from_millis(2)),
                    Err(e) => {
                        cancel_res = Err(e);
                        break;
                    }
                }
            }

            // Always close `write_end` BEFORE asserting so a failure never hangs in `worker.join()`.
            drop(write_end);

            assert_eq!(
                cancel_res,
                Ok(true),
                "CancelSynchronousIo failed or timed out before observing pending ReadFile"
            );

            let read_res = worker.join().unwrap();
            assert_eq!(read_res, Err(WinError(ERROR_OPERATION_ABORTED.0)));
        }

        let after = LiveCounters::snapshot();
        assert_eq!(after, before);
    }
}

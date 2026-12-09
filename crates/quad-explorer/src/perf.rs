//! Opt-in measurement marks for `cargo xtask perf` (docs/architecture.md §5).
//!
//! Off unless the `QX_PERF_OUT` environment variable names a file; then the app appends
//! `key=value` lines to it (times in Unix microseconds, the same clock `xtask` reads before it
//! launches the app). `QX_PERF_SCRIPT=tab_switch` makes the app open a second tab and switch
//! between the two (B5); `QX_PERF_NAV=<folder>` navigates pane 1 there once the start folder is
//! painted, marking `nav2_*` (B2/B3 in a running app); `QX_PERF_SCROLL=1` scrolls every visible
//! pane by 7 px per frame (B8); `QX_PERF_CHURN=<folder>` repeats "open that folder, page
//! through it (filling and evicting the icon caches), go back, settle 4 s" and writes the
//! process's handle / GDI / USER counts after each cycle (B6 zero-growth check).
//! `QX_PERF_KEYS=1` (with `QX_PERF_NAV`) posts Down keys to pane 1 from another thread, one at a
//! time (the next only after the previous one is handled), while the navigated folder is still
//! streaming, and writes `key_ms` (post → the pane's key handler runs) for each, including the
//! key still pending at completion, plus `key_timeout=1` if a key waited over 1 s (B11).
//! Nothing here runs, allocates or wakes when the variable is not set.

#![deny(unsafe_code)]

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Tab switches measured for B5 (the first two are warm-up).
const TAB_SWITCHES: u32 = 9;
/// Scroll frames: warm-up, then measured (10 s at 75 Hz), as in `spikes/ui-bench`.
const SCROLL_WARMUP_FRAMES: u32 = 30;
const SCROLL_MEASURED_FRAMES: usize = 750;
/// Pixels per frame; not a multiple of the row height, so partial rows are drawn.
pub const SCROLL_PX_PER_FRAME: i32 = 7;

/// Open/page/back cycles for the churn script (the first one is warm-up: it initialises the
/// shell's icon cache, so its counts are the baseline the rest must match exactly).
const CHURN_CYCLES: u32 = 6;
/// Settle after each cycle: longer than the shell thread's 2 s idle exit.
pub const CHURN_SETTLE_MS: u32 = 4_000;
/// Pixels per churn page; smaller than any pane, so every row gets painted.
pub const CHURN_PAGE_PX: i32 = 300;
/// Timer id on the main window for the churn settle.
pub const CHURN_TIMER_ID: usize = 0x5158_0001;

/// What the app should do next (posted to itself, never run inside `WM_PAINT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Navigate,
    OpenTab,
    SwitchTab,
    ScrollFrame,
    PageDown,
    GoBack,
    StartSettleTimer,
}

#[derive(Debug, PartialEq, Eq)]
enum Phase {
    /// Waiting for pane 1's navigation to finish.
    Loading,
    /// `QX_PERF_NAV` navigation posted but not started yet.
    NavPosted,
    WaitOpenedTab,
    SwitchPosted,
    Switching {
        started: Instant,
    },
    WaitRefresh,
    Scrolling,
    /// Churn: navigation into / back from the churn folder posted (`nav_seen` once it began).
    ChurnIn,
    ChurnPaging,
    ChurnBack,
    ChurnSettle,
    Done,
}

pub struct Probe {
    out: PathBuf,
    nav_target: Option<PathBuf>,
    expect_path: Option<qx_core::WidePath>,
    expect_panes: Option<usize>,
    /// 0 for the start folder, 1 for the `QX_PERF_NAV` navigation.
    nav_round: u8,
    tab_script: bool,
    scroll: bool,
    first_frame: bool,
    rows_marked: bool,
    complete_marked: bool,
    phase: Phase,
    switches: u32,
    frames: u32,
    last_frame: Option<Instant>,
    intervals: Vec<f32>,
    churn_dir: Option<PathBuf>,
    churn_cycles: u32,
    nav_seen: bool,
    settle_timer: Option<qx_win::user::TimerGuard>,
    keys_enabled: bool,
    keys: Option<Arc<KeySampler>>,
    keys_finishing: bool,
    key_ms: Vec<f64>,
}

/// B11: a posted key not handled within this is a failed run; no further key is posted.
const KEY_TIMEOUT: Duration = Duration::from_secs(1);
/// `KeySampler::posted_us` once sampling has stopped.
const KEYS_STOPPED: u64 = u64::MAX;

/// B11 sampler shared by the key-posting thread and the UI thread, with at most one key in
/// flight. Both threads measure against the same monotonic `epoch: Instant`. `posted_us` is 0
/// (no key pending), the monotonic post timestamp (microseconds >= 1 since `epoch`), or
/// `KEYS_STOPPED`; only the poster moves it off 0 to a post time, only the UI thread moves it
/// back, so a send time is never overwritten before its key is handled.
struct KeySampler {
    epoch: Instant,
    posted_us: AtomicU64,
    timed_out: AtomicBool,
}

impl KeySampler {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            posted_us: AtomicU64::new(0),
            timed_out: AtomicBool::new(false),
        }
    }

    /// Monotonic microseconds since `self.epoch` (clamped to `1..KEYS_STOPPED` so `0` stays
    /// reserved for "no key pending").
    #[inline]
    fn elapsed_us(&self) -> u64 {
        let raw = self.epoch.elapsed().as_micros();
        (raw.min(u128::from(KEYS_STOPPED - 1)) as u64).max(1)
    }

    /// Poster thread: post one key, wait until it is handled, repeat. Ends when sampling stops,
    /// a post fails, or a key is not handled within `timeout` (marked as timed out; that key
    /// stays pending so its handler, if it ever runs, still records its full wait).
    fn run(&self, timeout: Duration, mut post: impl FnMut() -> bool) {
        let timeout_us = timeout.as_micros().min(u128::from(u64::MAX)) as u64;
        loop {
            let t = self.elapsed_us();
            if self
                .posted_us
                .compare_exchange(0, t, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return; // stopped
            }
            if !post() {
                let _ = self
                    .posted_us
                    .compare_exchange(t, 0, Ordering::AcqRel, Ordering::Acquire);
                return;
            }
            while self.posted_us.load(Ordering::Acquire) == t {
                if self.elapsed_us().saturating_sub(t) >= timeout_us {
                    self.timed_out.store(true, Ordering::Release);
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// UI thread, the key handler runs: records the pending key's wait using the same monotonic
    /// clock as the poster.
    fn handled(&self) -> Option<f64> {
        self.handled_at(self.elapsed_us())
    }

    /// Core of `handled`, accepting an explicit monotonic timestamp (`elapsed_us`) for unit tests.
    /// A wait at or past `KEY_TIMEOUT` times the run out and stops posting here, so it cannot slip
    /// through when this acknowledgement beats the poster's next poll.
    fn handled_at(&self, now_us: u64) -> Option<f64> {
        let posted = self.posted_us.load(Ordering::Acquire);
        if posted == 0 || posted == KEYS_STOPPED {
            return None;
        }
        let waited = now_us.saturating_sub(posted);
        let late = waited >= KEY_TIMEOUT.as_micros() as u64;
        let next = if late { KEYS_STOPPED } else { 0 };
        self.posted_us
            .compare_exchange(posted, next, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        if late {
            self.timed_out.store(true, Ordering::Release);
        }
        Some(waited as f64 / 1000.0)
    }

    /// UI thread: stop sampling if no key is pending; false while one still is.
    fn try_stop(&self) -> bool {
        match self
            .posted_us
            .compare_exchange(0, KEYS_STOPPED, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => true,
            Err(v) => v == KEYS_STOPPED,
        }
    }
}

pub fn now_us() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros())
}

impl Probe {
    /// Returns a probe only when `QX_PERF_OUT` is set.
    pub fn from_env() -> Option<Self> {
        let out = PathBuf::from(std::env::var_os("QX_PERF_OUT")?);
        let expect_path = std::env::var_os("QX_PERF_EXPECT_PATH")
            .and_then(|v| qx_core::WidePath::from_os_str(&v).ok());
        let expect_panes = std::env::var("QX_PERF_EXPECT_PANES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok());
        Some(Self {
            out,
            nav_target: std::env::var_os("QX_PERF_NAV").map(PathBuf::from),
            expect_path,
            expect_panes,
            nav_round: 0,
            tab_script: std::env::var("QX_PERF_SCRIPT").as_deref() == Ok("tab_switch"),
            scroll: std::env::var("QX_PERF_SCROLL").as_deref() == Ok("1"),
            first_frame: false,
            rows_marked: false,
            complete_marked: false,
            phase: Phase::Loading,
            switches: 0,
            frames: 0,
            last_frame: None,
            intervals: Vec::new(),
            churn_dir: std::env::var_os("QX_PERF_CHURN").map(PathBuf::from),
            churn_cycles: 0,
            nav_seen: false,
            settle_timer: None,
            keys_enabled: std::env::var("QX_PERF_KEYS").as_deref() == Ok("1"),
            keys: None,
            keys_finishing: false,
            key_ms: Vec::new(),
        })
    }

    #[cfg(test)]
    pub fn new_for_b1_test(
        out: PathBuf,
        expect_path: Option<qx_core::WidePath>,
        expect_panes: Option<usize>,
    ) -> Self {
        Self {
            out,
            nav_target: None,
            expect_path,
            expect_panes,
            nav_round: 0,
            tab_script: false,
            scroll: false,
            first_frame: false,
            rows_marked: false,
            complete_marked: false,
            phase: Phase::Loading,
            switches: 0,
            frames: 0,
            last_frame: None,
            intervals: Vec::new(),
            churn_dir: None,
            churn_cycles: 0,
            nav_seen: false,
            settle_timer: None,
            keys_enabled: false,
            keys: None,
            keys_finishing: false,
            key_ms: Vec::new(),
        }
    }

    /// Returns `true` when the painted layout and pane 0 path match the expected restored
    /// session target (or when no explicit expectation was configured).
    pub fn matches_expected_start(
        &self,
        visible_panes: usize,
        pane0_path: &qx_core::WidePath,
    ) -> bool {
        if let Some(expected_n) = self.expect_panes
            && visible_panes != expected_n
        {
            return false;
        }
        if let Some(ref expected) = self.expect_path {
            fn trim_sep(s: &[u16]) -> &[u16] {
                if s.len() > 3 && s.last().copied() == Some(b'\\' as u16) {
                    &s[..s.len() - 1]
                } else {
                    s
                }
            }
            let a = expected.display_utf16();
            let b = pane0_path.display_utf16();
            let a = trim_sep(&a);
            let b = trim_sep(&b);
            if a.len() != b.len() {
                return false;
            }
            for (&x, &y) in a.iter().zip(b.iter()) {
                let lx = if (b'A' as u16..=b'Z' as u16).contains(&x) {
                    x + 32
                } else {
                    x
                };
                let ly = if (b'A' as u16..=b'Z' as u16).contains(&y) {
                    y + 32
                } else {
                    y
                };
                if lx != ly {
                    return false;
                }
            }
        }
        true
    }

    #[cfg(test)]
    pub fn first_frame_marked(&self) -> bool {
        self.first_frame
    }

    fn write(&self, line: &str) {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.out)
        {
            let _ = writeln!(f, "{line}");
        }
    }

    pub fn mark(&self, key: &str) {
        self.write(&format!("{key}={}", now_us()));
    }

    /// Pane 1 started a navigation (startup or later).
    pub fn on_nav_start(&mut self) {
        if matches!(self.phase, Phase::ChurnIn | Phase::ChurnBack) {
            self.nav_seen = true;
        } else if self.phase == Phase::NavPosted {
            self.nav_round = 1;
            self.rows_marked = false;
            self.complete_marked = false;
            self.phase = Phase::Loading;
            self.mark("nav2_start");
        } else if self.phase == Phase::Loading && !self.complete_marked {
            self.mark("nav_start");
        }
    }

    /// The `QX_PERF_NAV` folder, once (the app posts the navigation for `Action::Navigate`).
    pub fn nav_target(&self) -> Option<&std::path::Path> {
        if self.phase == Phase::ChurnIn {
            self.churn_dir.as_deref()
        } else {
            self.nav_target.as_deref()
        }
    }

    /// Churn paging reached the bottom of the folder: go back next.
    pub fn churn_paged_to_end(&mut self) {
        self.phase = Phase::ChurnBack;
        self.nav_seen = false;
    }

    pub fn set_settle_timer(&mut self, timer: Option<qx_win::user::TimerGuard>) {
        self.settle_timer = timer;
    }

    /// The churn settle timer fired: record the counts, then start the next cycle or finish.
    /// `evictions` are the icon caches' cumulative (type, per-file) eviction counts.
    pub fn churn_settled(&mut self, evictions: (u64, u64)) -> Option<Action> {
        if self.phase != Phase::ChurnSettle {
            return None;
        }
        self.settle_timer = None;
        let (gdi, user) = qx_win::metrics::current_process_gui_counts();
        let handles = qx_win::metrics::current_process_handle_count().unwrap_or(0);
        self.write(&format!(
            "churn_handles={handles}\nchurn_gdi={gdi}\nchurn_user={user}\n\
             churn_type_evictions={}\nchurn_file_evictions={}",
            evictions.0, evictions.1
        ));
        self.churn_cycles += 1;
        if self.churn_cycles >= CHURN_CYCLES {
            self.phase = Phase::Done;
            self.write("churn_done=1");
            return None;
        }
        self.phase = Phase::ChurnIn;
        self.nav_seen = false;
        Some(Action::Navigate)
    }

    /// Called after every pane paint. `first_pane` is pane 1; `all_visible_complete` says every
    /// visible pane finished loading. Returns the next scripted step, if any.
    pub fn after_paint(
        &mut self,
        first_pane: bool,
        rows: usize,
        loading: bool,
        all_visible_complete: bool,
    ) -> Option<Action> {
        if !self.first_frame && (first_pane || self.expect_path.is_none()) {
            self.first_frame = true;
            qx_win::user::dwm_flush(); // the compositor has run once with this frame (§1.1)
            self.mark("first_frame");
        }
        if !first_pane || self.phase == Phase::NavPosted {
            return self.maybe_start_scroll(all_visible_complete);
        }
        let prefix = if self.nav_round == 1 { "nav2_" } else { "" };
        if !self.rows_marked && rows > 0 {
            self.rows_marked = true;
            self.mark(&format!("{prefix}rows_painted"));
        }
        if !self.complete_marked && !loading {
            self.complete_marked = true;
            self.mark(&format!("{prefix}complete_painted"));
            self.write(&format!(
                "private_bytes={}",
                qx_win::metrics::current_process_private_bytes().unwrap_or(0)
            ));
            self.finish_keys();
        }
        match self.phase {
            Phase::Loading if self.complete_marked && self.churn_dir.is_some() => {
                self.phase = Phase::ChurnIn;
                self.nav_seen = false;
                Some(Action::Navigate)
            }
            Phase::ChurnIn if self.nav_seen && !loading => {
                self.write(&format!("churn_rows={rows}"));
                if rows == 0 {
                    // Empty or failed listing: nothing to page through, so stop; xtask rejects it.
                    self.phase = Phase::Done;
                    self.write("churn_done=1");
                    return None;
                }
                self.phase = Phase::ChurnPaging;
                Some(Action::PageDown)
            }
            Phase::ChurnBack if self.nav_seen && !loading => {
                self.phase = Phase::ChurnSettle;
                Some(Action::StartSettleTimer)
            }
            Phase::Loading
                if self.complete_marked && self.nav_round == 0 && self.nav_target.is_some() =>
            {
                self.phase = Phase::NavPosted;
                Some(Action::Navigate)
            }
            Phase::Loading if self.complete_marked && self.tab_script => {
                self.phase = Phase::WaitOpenedTab;
                Some(Action::OpenTab)
            }
            Phase::WaitOpenedTab | Phase::WaitRefresh if !loading && rows > 0 => {
                if self.switches >= TAB_SWITCHES {
                    self.phase = Phase::Done;
                    self.write("tab_switch_done=1");
                    return None;
                }
                self.phase = Phase::SwitchPosted;
                Some(Action::SwitchTab)
            }
            Phase::Switching { started } => {
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                self.switches += 1;
                if self.switches > 2 {
                    self.write(&format!("tab_switch_ms={ms:.3}"));
                }
                self.phase = Phase::WaitRefresh;
                None
            }
            _ => self.maybe_start_scroll(all_visible_complete),
        }
    }

    /// B11: pane 1 (`pane`) shows the first rows of the `QX_PERF_NAV` folder and is still
    /// loading: start posting Down keys to it from another thread, one at a time.
    pub fn maybe_start_keys(&mut self, pane: isize, rows: usize, loading: bool) {
        if !self.keys_enabled || self.nav_round != 1 || self.keys.is_some() || rows == 0 || !loading
        {
            return;
        }
        let sampler = Arc::new(KeySampler::new());
        let poster = sampler.clone();
        std::thread::spawn(move || {
            let hwnd = windows::Win32::Foundation::HWND(pane as *mut core::ffi::c_void);
            let down = windows::Win32::UI::Input::KeyboardAndMouse::VK_DOWN.0 as usize;
            poster.run(KEY_TIMEOUT, || {
                qx_win::user::post_message(
                    hwnd,
                    windows::Win32::UI::WindowsAndMessaging::WM_KEYDOWN,
                    windows::Win32::Foundation::WPARAM(down),
                    windows::Win32::Foundation::LPARAM(1),
                )
            });
        });
        self.keys = Some(sampler);
    }

    /// Pane 1's key handler is running: record how long the posted key waited.
    pub fn key_handled(&mut self) {
        if let Some(ms) = self.keys.as_ref().and_then(|k| k.handled()) {
            self.key_ms.push(ms);
        }
        if self.keys_finishing {
            self.try_finish_keys();
        }
    }

    /// The `QX_PERF_NAV` folder is complete: stop posting, then write the B11 samples once the
    /// key still in flight (if any) is handled.
    fn finish_keys(&mut self) {
        if !self.keys_enabled || self.nav_round != 1 {
            return;
        }
        self.keys_enabled = false;
        self.keys_finishing = true;
        self.try_finish_keys();
    }

    fn try_finish_keys(&mut self) {
        if self.keys.as_ref().is_some_and(|k| !k.try_stop()) {
            return; // a key is still pending: its handler calls back here
        }
        self.keys_finishing = false;
        let timed_out = self
            .keys
            .take()
            .is_some_and(|k| k.timed_out.load(Ordering::Acquire));
        let mut lines: String = self
            .key_ms
            .iter()
            .map(|ms| {
                format!(
                    "key_ms={ms:.3}
"
                )
            })
            .collect();
        if timed_out {
            lines.push_str(
                "key_timeout=1
",
            );
        }
        lines.push_str("keys_done=1");
        self.write(&lines);
    }

    /// The posted tab switch is about to run: B5 is timed from here to the next pane 1 paint.
    pub fn switch_started(&mut self) {
        self.phase = Phase::Switching {
            started: Instant::now(),
        };
    }

    fn maybe_start_scroll(&mut self, all_visible_complete: bool) -> Option<Action> {
        if self.scroll && self.phase == Phase::Loading && all_visible_complete {
            self.phase = Phase::Scrolling;
            self.mark("scroll_start");
            return Some(Action::ScrollFrame);
        }
        None
    }

    /// Records one presented scroll frame; returns `true` while more frames are wanted.
    /// `display_hz` is the monitor's refresh rate, read independently of these frames.
    pub fn scroll_frame_done(&mut self, display_hz: impl FnOnce() -> Option<f64>) -> bool {
        if self.phase != Phase::Scrolling {
            return false;
        }
        let now = Instant::now();
        self.frames += 1;
        if self.frames > SCROLL_WARMUP_FRAMES
            && let Some(last) = self.last_frame
        {
            self.intervals.push((now - last).as_secs_f32() * 1000.0);
        }
        self.last_frame = Some(now);
        if self.intervals.len() < SCROLL_MEASURED_FRAMES {
            return true;
        }
        let mut v = std::mem::take(&mut self.intervals);
        v.sort_by(f32::total_cmp);
        let pct = |p: f32| v[((v.len() - 1) as f32 * p) as usize];
        let median = pct(0.5);
        let display_hz = display_hz().unwrap_or(0.0);
        // A frame is janky when it took more than 1.5 display intervals (one missed vsync); a
        // steady 30 fps on a 60 Hz display is all janky. Unknown rate: fall back to the median.
        let period = if display_hz > 0.0 {
            1000.0 / display_hz as f32
        } else {
            median
        };
        let janky = v.iter().filter(|&&x| x > period * 1.5).count();
        let fps = v.len() as f32 * 1000.0 / v.iter().sum::<f32>().max(0.001);
        self.write(&format!(
            "fps={fps:.1}\ndisplay_hz={display_hz:.2}\np50_ms={median:.2}\np99_ms={:.2}\njanky={janky}\nscroll_done=1",
            pct(0.99)
        ));
        self.phase = Phase::Done;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// A handler slower than the timeout: no second key is posted, the run is marked timed
    /// out, and the late key is recorded with its full wait, never as a short sample.
    #[test]
    fn delayed_key_is_a_timeout_and_a_long_sample() {
        let sampler = Arc::new(KeySampler::new());
        let (tx, rx) = mpsc::channel();
        let poster = sampler.clone();
        let t = std::thread::spawn(move || {
            poster.run(Duration::from_millis(50), || tx.send(()).is_ok())
        });
        rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(150)); // the UI thread is busy
        t.join().unwrap(); // the poster gave up after the timeout
        assert!(rx.try_recv().is_err(), "a second key was posted");
        assert!(sampler.timed_out.load(Ordering::Acquire));
        let ms = sampler.handled().unwrap();
        assert!(ms >= 150.0, "{ms}");
        assert!(sampler.try_stop());
    }

    /// The handler acknowledges a key 1,001 ms after its post, before the poster's own poll
    /// notices: the run still times out and no further key is posted.
    #[test]
    fn late_ack_that_beats_the_poll_times_out() {
        let sampler = Arc::new(KeySampler::new());
        let (tx, rx) = mpsc::channel();
        let poster = sampler.clone();
        let t =
            std::thread::spawn(move || poster.run(Duration::from_secs(60), || tx.send(()).is_ok()));
        rx.recv().unwrap();
        let ms = sampler
            .handled_at(sampler.elapsed_us() + 1_001_000)
            .unwrap();
        assert!(ms >= 1001.0, "{ms}");
        assert!(sampler.timed_out.load(Ordering::Acquire));
        t.join().unwrap(); // the poster stopped instead of posting the next key
        assert!(
            rx.try_recv().is_err(),
            "a key was posted after the late one"
        );
        assert!(sampler.try_stop());
    }

    /// One key in flight at a time; stopping waits for the pending key, which is counted.
    #[test]
    fn one_key_in_flight_and_the_last_one_counts() {
        let sampler = Arc::new(KeySampler::new());
        let (tx, rx) = mpsc::channel();
        let poster = sampler.clone();
        let t =
            std::thread::spawn(move || poster.run(Duration::from_secs(5), || tx.send(()).is_ok()));
        for _ in 0..3 {
            rx.recv().unwrap();
            assert!(sampler.handled().is_some());
        }
        rx.recv().unwrap();
        assert!(!sampler.try_stop(), "stopped with a key pending");
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            rx.try_recv().is_err(),
            "a second key was posted while one was pending"
        );
        assert!(sampler.handled().unwrap() >= 30.0);
        while !sampler.try_stop() {
            rx.recv().unwrap();
            sampler.handled();
        }
        t.join().unwrap();
        assert!(!sampler.timed_out.load(Ordering::Acquire));
        assert_eq!(sampler.handled(), None);
    }
}

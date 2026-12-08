//! Shared test data and the bench protocol every UI spike speaks.
//! Args: `--out <file> --t0 <unix µs at launch> [--scroll]`. The app calls
//! `Bench::after_frame` after each presented frame and appends `key=value`
//! lines to `<file>`, which the `bench` harness polls.
//! Startup is recorded at one point for every toolkit: after the first frame was
//! presented (swap/EndDraw/EndPaint returned) and then `DwmFlush` returned, i.e. the
//! compositor has run once with that frame.
use std::io::Write;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const PANES: usize = 4;
pub const ROWS: usize = 10_000;
pub const WIDTH: u32 = 1600;
pub const HEIGHT: u32 = 1000;
pub const ROW_H: f32 = 20.0;
const SCROLL_PX_PER_FRAME: f32 = 7.0; // not a multiple of ROW_H, so partial rows are drawn
const WARMUP_FRAMES: u32 = 30;
const MEASURED_FRAMES: usize = 750; // 10 s at 75 Hz

pub struct Row {
    pub name: String,
    pub size: String,
    pub modified: String,
}

/// 4 panes x 10,000 distinct rows, mixed Korean/English names.
pub fn panes() -> Vec<Vec<Row>> {
    (0..PANES)
        .map(|p| {
            (0..ROWS)
                .map(|i| Row {
                    name: if i % 3 == 0 {
                        format!("{i:05} 보고서_분기별_{p}_최종본.xlsx")
                    } else {
                        format!("{i:05} project_notes_pane{p}_draft.txt")
                    },
                    size: format!("{} KB", (i * 7919 + p * 31) % 900_000 + 1),
                    modified: format!(
                        "2026-{:02}-{:02} {:02}:{:02}",
                        i % 12 + 1,
                        i % 28 + 1,
                        i % 24,
                        i % 60
                    ),
                })
                .collect()
        })
        .collect()
}

pub struct Bench {
    out: Option<std::path::PathBuf>,
    t0_us: u128,
    scroll: bool,
    frames: u32,
    last: Option<Instant>,
    intervals: Vec<f32>,
    done: bool,
}

impl Bench {
    pub fn from_args() -> Self {
        let args: Vec<String> = std::env::args().collect();
        let val = |k: &str| {
            args.iter()
                .position(|a| a == k)
                .and_then(|i| args.get(i + 1))
                .cloned()
        };
        Bench {
            out: val("--out").map(Into::into),
            t0_us: val("--t0").and_then(|v| v.parse().ok()).unwrap_or(0),
            scroll: args.iter().any(|a| a == "--scroll"),
            frames: 0,
            last: None,
            intervals: Vec::with_capacity(MEASURED_FRAMES),
            done: false,
        }
    }

    /// True while the app must keep producing frames.
    pub fn animating(&self) -> bool {
        self.scroll && !self.done
    }

    /// Vertical scroll offset in px for this frame (0 when not scrolling).
    pub fn scroll_offset(&self) -> f32 {
        if !self.scroll {
            return 0.0;
        }
        let max = ROWS as f32 * ROW_H - 400.0;
        (self.frames as f32 * SCROLL_PX_PER_FRAME) % max
    }

    /// Call once after every presented frame.
    pub fn after_frame(&mut self) {
        let now = Instant::now();
        self.frames += 1;
        if self.frames == 1 {
            unsafe { windows_sys::Win32::Graphics::Dwm::DwmFlush() };
            let now_us = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_micros();
            self.write(&format!(
                "startup_ms={:.1}\n",
                now_us.saturating_sub(self.t0_us) as f64 / 1000.0
            ));
        }
        if self.animating() && self.frames > WARMUP_FRAMES {
            if let Some(last) = self.last {
                self.intervals.push((now - last).as_secs_f32() * 1000.0);
            }
            if self.intervals.len() == MEASURED_FRAMES {
                self.done = true;
                let mut v = self.intervals.clone();
                v.sort_by(f32::total_cmp);
                let pct = |p: f32| v[((v.len() - 1) as f32 * p) as usize];
                let median = pct(0.5);
                let janky = v.iter().filter(|&&x| x > median * 1.5).count();
                let fps = v.len() as f32 * 1000.0 / v.iter().sum::<f32>();
                self.write(&format!(
                    "fps={fps:.1}\np50_ms={median:.2}\np99_ms={:.2}\nmax_ms={:.2}\njanky={janky}\nscroll_done=1\n",
                    pct(0.99),
                    v[v.len() - 1]
                ));
            }
        }
        self.last = Some(now);
    }

    fn write(&self, s: &str) {
        if let Some(p) = &self.out {
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .unwrap();
            f.write_all(s.as_bytes()).unwrap();
        }
    }
}

/// Whole-machine CPU busy % over `ms` milliseconds (all cores), from `GetSystemTimes`.
pub fn system_busy_percent(ms: u64) -> f64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;
    let sample = || {
        let z = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut i, mut k, mut u) = (z, z, z);
        unsafe { GetSystemTimes(&mut i, &mut k, &mut u) };
        let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64;
        (t(i), t(k) + t(u)) // kernel time includes idle time
    };
    let (i0, t0) = sample();
    std::thread::sleep(std::time::Duration::from_millis(ms));
    let (i1, t1) = sample();
    100.0 * (1.0 - (i1 - i0) / (t1 - t0).max(1.0))
}

/// Above this whole-machine load, timings are not comparable (a run at 84-100 % load showed 2x
/// startup). Resident services on a normal desktop can keep 2 of 12 logical cores busy (~17 %),
/// so the limit sits above that; the actual load is printed next to every result.
pub const MAX_BACKGROUND_LOAD: f64 = 25.0;

/// Waits up to 60 s for background CPU load to drop below `MAX_BACKGROUND_LOAD` and returns the
/// last reading. Panics if it never does, unless `QX_BENCH_ALLOW_LOAD=1` is set (then it only warns).
pub fn wait_until_quiet() -> f64 {
    let mut load = 0.0;
    for _ in 0..120 {
        load = system_busy_percent(500);
        if load < MAX_BACKGROUND_LOAD {
            return load;
        }
    }
    let msg = format!(
        "background CPU load {load:.0} % stays above {MAX_BACKGROUND_LOAD} %; timings would be wrong"
    );
    if std::env::var("QX_BENCH_ALLOW_LOAD").as_deref() == Ok("1") {
        eprintln!("warning: {msg}");
        load
    } else {
        panic!(
            "{msg}. Stop other work (builds, indexing) or set QX_BENCH_ALLOW_LOAD=1 to measure anyway."
        );
    }
}

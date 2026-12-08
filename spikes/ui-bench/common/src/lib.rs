//! Shared test data and the bench protocol every UI spike speaks.
//! Args: `--out <file> --t0 <unix µs at launch> [--scroll]`. The app calls
//! `Bench::after_frame` after each presented frame and appends `key=value`
//! lines to `<file>`, which the `bench` harness polls.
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

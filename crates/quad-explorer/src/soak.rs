//! Self-driving soak runner compiled ONLY with the `soak` feature (docs/architecture.md §4.6).
//!
//! Drives the real command layer through repeated cycles of:
//! open tab -> navigate to 10k folder & wait for load -> sort by each column ->
//! switch layouts 1 -> 2 -> 4 -> 1 -> go back -> close tab -> open & close rename box ->
//! copy & permanently delete a small file -> (optional) exercise Windows shell context menu.

#![deny(unsafe_code)]

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use qx_core::WidePath;
use qx_win::user::TimerGuard;

/// Timer ID on `main_hwnd` used only while waiting for `xtask soak` checkpoint ack.
pub const SOAK_ACK_TIMER_ID: usize = 0x5158_0002;

/// Minimum expected row count in the `f10k` soak fixture (§4.6).
pub const EXPECTED_F10K_ROWS: usize = 10_000;

/// Configuration parsed from hidden `--soak*` flags (compiled only under `feature = "soak"`).
#[derive(Debug, Clone)]
pub struct SoakConfig {
    /// Target iteration count (`0` means run until `max_seconds` expires).
    pub iterations: u64,
    /// Optional wall-clock limit in seconds (used by `cargo xtask soak --hours`).
    pub max_seconds: Option<u64>,
    /// Emit a sample checkpoint every N iterations (default 100 per §4.6).
    pub sample_every: u64,
    /// Progress file where the app appends `sample=<iter>` and `done=<iter>`.
    pub out_path: Option<PathBuf>,
    /// Optional ack file written by `xtask soak` with `<iter>` after capturing external metrics.
    pub ack_path: Option<PathBuf>,
    /// 10,000-file fixture directory.
    pub f10k_dir: WidePath,
    /// Scratch source directory containing `soak-seed.txt`.
    pub src_dir: WidePath,
    /// Empty scratch destination directory for copy + delete.
    pub dst_dir: WidePath,
    /// Filename inside `src_dir` copied to `dst_dir` and deleted each iteration.
    pub seed_name: Vec<u16>,
    /// Also exercise the Windows shell context menu on `"qx-shell"` each iteration (§3.3, §4.6).
    pub windows_menu: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoakPhase {
    WaitInit,
    OpenTabAndNav10k,
    Wait10kLoad,
    SortColumns,
    SwitchLayouts,
    WaitLayout4,
    BackAndCloseTab,
    WaitBackLoad,
    CloseTabAndOpenRename,
    CloseRenameAndCopy,
    WaitCopy { target_completions: u64 },
    DeleteCopied,
    WaitDelete { target_completions: u64 },
    WaitWindowsMenu,
    WaitAck { iter: u64 },
    Done,
}

pub struct SoakRunner {
    pub cfg: SoakConfig,
    pub phase: SoakPhase,
    pub completed_iters: u64,
    pub started: Instant,
    pub windows_menu_done: Option<Arc<AtomicBool>>,
    pub ack_timer: Option<TimerGuard>,
    pub failed: bool,
}

impl SoakRunner {
    pub fn new(cfg: SoakConfig) -> Self {
        Self {
            cfg,
            phase: SoakPhase::WaitInit,
            completed_iters: 0,
            started: Instant::now(),
            windows_menu_done: None,
            ack_timer: None,
            failed: false,
        }
    }

    pub fn is_finished(&self) -> bool {
        if self.cfg.iterations > 0 && self.completed_iters >= self.cfg.iterations {
            return true;
        }
        if let Some(secs) = self.cfg.max_seconds
            && self.started.elapsed() >= Duration::from_secs(secs)
        {
            return true;
        }
        false
    }

    pub fn should_sample(&self) -> bool {
        if self.completed_iters == 0 {
            return false;
        }
        let step = self.cfg.sample_every.max(1);
        self.completed_iters.is_multiple_of(step) || self.is_finished()
    }

    pub fn write_mark(&self, line: &str) {
        let Some(ref path) = self.cfg.out_path else {
            return;
        };
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{line}");
        }
    }

    pub fn ack_received(&self, iter: u64) -> bool {
        let Some(ref path) = self.cfg.ack_path else {
            return true;
        };
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .is_some_and(|acked| acked >= iter)
    }

    pub fn windows_menu_finished(&self) -> bool {
        self.windows_menu_done
            .as_ref()
            .is_none_or(|flag| flag.load(Ordering::Acquire))
    }
}

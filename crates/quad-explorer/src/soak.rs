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
#[cfg_attr(not(feature = "soak"), allow(dead_code))]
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

#[cfg_attr(not(feature = "soak"), allow(dead_code))]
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
    WaitAck { iter: u64, is_final: bool },
    Done,
}

/// Decision returned by [`SoakRunner::finish_iteration`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoakIterDecision {
    Continue,
    EmitSample {
        iter: u64,
        wait_ack: bool,
        is_final: bool,
    },
}

/// Decision returned by [`SoakRunner::poll_ack`] while in [`SoakPhase::WaitAck`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoakAckDecision {
    Waiting,
    Continue,
    Exit { completed_iters: u64 },
}

#[cfg_attr(not(feature = "soak"), allow(dead_code))]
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

    /// Completes one soak iteration and latches `is_final` for this checkpoint once.
    ///
    /// If `is_final` is `true`, a checkpoint is ALWAYS emitted (with `final=1`), so a timed
    /// `--hours` run can never exit without emitting a final sample and waiting for its ack.
    pub fn finish_iteration(&mut self) -> SoakIterDecision {
        self.completed_iters += 1;
        let is_final = self.is_finished();
        let step = self.cfg.sample_every.max(1);
        if is_final || self.completed_iters.is_multiple_of(step) {
            let iter = self.completed_iters;
            let wait_ack = self.cfg.ack_path.is_some();
            self.phase = if wait_ack {
                SoakPhase::WaitAck { iter, is_final }
            } else if is_final {
                SoakPhase::Done
            } else {
                SoakPhase::OpenTabAndNav10k
            };
            SoakIterDecision::EmitSample {
                iter,
                wait_ack,
                is_final,
            }
        } else {
            self.phase = SoakPhase::OpenTabAndNav10k;
            SoakIterDecision::Continue
        }
    }

    /// Advances [`SoakPhase::WaitAck`] using ONLY the latched `is_final` flag from when the
    /// sample was emitted. If a `--hours` deadline expires while waiting for an ordinary
    /// (`is_final = false`) sample's ack, the runner continues into one more iteration whose
    /// checkpoint latches `is_final = true` and waits for `xtask` to acknowledge it before exit.
    pub fn poll_ack(&mut self, iter: u64, is_final: bool) -> SoakAckDecision {
        if !self.ack_received(iter) {
            return SoakAckDecision::Waiting;
        }
        self.ack_timer = None;
        if is_final {
            self.write_mark(&format!("done={}", self.completed_iters));
            self.phase = SoakPhase::Done;
            SoakAckDecision::Exit {
                completed_iters: self.completed_iters,
            }
        } else {
            self.phase = SoakPhase::OpenTabAndNav10k;
            SoakAckDecision::Continue
        }
    }

    /// Formats the sample checkpoint line (`sample=<iter>` or `sample=<iter> final=1`).
    pub fn format_sample_mark(iter: u64, is_final: bool) -> String {
        if is_final {
            format!("sample={iter} final=1")
        } else {
            format!("sample={iter}")
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_deadline_during_ordinary_ack_emits_final_sample_and_waits_for_final_ack() {
        let dir = std::env::temp_dir().join(format!(
            "qx-soak-latch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let out_path = dir.join("out.txt");
        let ack_path = dir.join("ack.txt");

        let wp = WidePath::from_os_str(dir.as_os_str()).unwrap();
        let mut runner = SoakRunner::new(SoakConfig {
            iterations: 0,
            max_seconds: Some(1),
            sample_every: 2,
            out_path: Some(out_path.clone()),
            ack_path: Some(ack_path.clone()),
            f10k_dir: wp.clone(),
            src_dir: wp.clone(),
            dst_dir: wp,
            seed_name: "seed.txt".encode_utf16().collect(),
            windows_menu: false,
        });
        assert!(runner.windows_menu_finished());
        assert_eq!(EXPECTED_F10K_ROWS, 10_000);
        assert_eq!(SOAK_ACK_TIMER_ID, 0x5158_0002);

        // Iter 1: before deadline, not on sample_every=2 boundary -> Continue.
        assert_eq!(runner.finish_iteration(), SoakIterDecision::Continue);
        assert_eq!(runner.phase, SoakPhase::OpenTabAndNav10k);

        // Iter 2: before deadline, on sample_every=2 boundary -> ordinary sample (is_final=false).
        assert_eq!(
            runner.finish_iteration(),
            SoakIterDecision::EmitSample {
                iter: 2,
                wait_ack: true,
                is_final: false,
            }
        );
        assert_eq!(
            runner.phase,
            SoakPhase::WaitAck {
                iter: 2,
                is_final: false,
            }
        );
        runner.write_mark(&SoakRunner::format_sample_mark(2, false));
        assert_eq!(runner.poll_ack(2, false), SoakAckDecision::Waiting);

        // Simulate the --hours deadline expiring WHILE ordinary ack=2 is still pending.
        runner.started = Instant::now() - Duration::from_secs(5);
        assert!(runner.is_finished());

        // Ack iter 2: runner MUST NOT exit here; it must continue so the next checkpoint emits final=1.
        std::fs::write(&ack_path, "2").unwrap();
        assert_eq!(runner.poll_ack(2, false), SoakAckDecision::Continue);
        assert_eq!(runner.phase, SoakPhase::OpenTabAndNav10k);
        assert!(
            !std::fs::read_to_string(&out_path)
                .unwrap()
                .contains("done="),
            "must not write done= before a final=1 checkpoint is emitted and acked"
        );

        // Iter 3: deadline already passed -> latches is_final=true even though 3 % 2 != 0!
        assert_eq!(
            runner.finish_iteration(),
            SoakIterDecision::EmitSample {
                iter: 3,
                wait_ack: true,
                is_final: true,
            }
        );
        assert_eq!(
            runner.phase,
            SoakPhase::WaitAck {
                iter: 3,
                is_final: true,
            }
        );
        runner.write_mark(&SoakRunner::format_sample_mark(3, true));
        // Still waiting until xtask finishes end-idle sampling and writes ack=3.
        assert_eq!(runner.poll_ack(3, true), SoakAckDecision::Waiting);

        // Once xtask acknowledges final sample 3, runner writes done=3 and exits cleanly.
        std::fs::write(&ack_path, "3").unwrap();
        assert_eq!(
            runner.poll_ack(3, true),
            SoakAckDecision::Exit { completed_iters: 3 }
        );
        assert_eq!(runner.phase, SoakPhase::Done);
        let marks = std::fs::read_to_string(&out_path).unwrap();
        assert_eq!(marks, "sample=2\nsample=3 final=1\ndone=3\n");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

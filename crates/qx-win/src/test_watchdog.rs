//! Test-only watchdog: aborts the test process when a step outlives its deadline, so a hang
//! (for example a `Drop` that never returns) fails fast instead of being timed after it returns.

use std::sync::mpsc;
use std::time::Duration;

use crate::OwnedThread;

/// Armed until dropped (or `disarm`ed); past `limit` it prints `what` and aborts the process.
pub struct Watchdog {
    tx: Option<mpsc::Sender<()>>,
    thread: Option<OwnedThread>,
}

impl Watchdog {
    pub fn arm(what: &'static str, limit: Duration) -> Self {
        let (tx, rx) = mpsc::channel::<()>();
        let thread = OwnedThread::spawn("qx-test-watchdog", move || {
            // A dropped sender (disarm) wakes this with `Disconnected`; only a timeout aborts.
            if let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(limit) {
                eprintln!("watchdog: {what} did not finish within {limit:?}; aborting");
                std::process::abort();
            }
        })
        .expect("spawn watchdog thread");
        Self {
            tx: Some(tx),
            thread: Some(thread),
        }
    }

    pub fn disarm(self) {}
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        drop(self.tx.take());
        drop(self.thread.take()); // joins
    }
}

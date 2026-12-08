//! Owned OS thread wrapper tracked by debug live counters and joined on drop.

use std::io;
use std::thread::{self, JoinHandle};

/// Guard dropped inside the worker thread so the debug thread counter drops as the thread exits.
struct ThreadExitGuard;

impl Drop for ThreadExitGuard {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        crate::counters::dec(&crate::counters::THREADS);
    }
}

/// An owned thread that is tracked by debug live counters and joined when dropped.
#[derive(Debug)]
pub struct OwnedThread<T = ()> {
    handle: Option<JoinHandle<T>>,
}

impl<T: Send + 'static> OwnedThread<T> {
    /// Spawns a named OS thread tracked by the live thread counter.
    pub fn spawn<F>(name: impl Into<String>, f: F) -> io::Result<Self>
    where
        F: FnOnce() -> T + Send + 'static,
    {
        #[cfg(debug_assertions)]
        crate::counters::inc(&crate::counters::THREADS);

        let res = thread::Builder::new().name(name.into()).spawn(move || {
            let _guard = ThreadExitGuard;
            f()
        });

        match res {
            Ok(handle) => Ok(Self {
                handle: Some(handle),
            }),
            Err(err) => {
                #[cfg(debug_assertions)]
                crate::counters::dec(&crate::counters::THREADS);
                Err(err)
            }
        }
    }

    /// Explicitly joins the thread and returns its output.
    pub fn join(mut self) -> thread::Result<T> {
        match self.handle.take() {
            Some(h) => h.join(),
            None => unreachable!("OwnedThread handle was already joined"),
        }
    }

    /// Detaches a worker thread that is genuinely stuck in an uninterruptible kernel call
    /// (e.g. a dead SMB server during shutdown per docs/architecture.md §2.2 & §4.4).
    ///
    /// The `ThreadExitGuard` inside the thread still decrements the live thread counter if/when
    /// the kernel call eventually returns.
    pub fn detach_stuck(mut self) {
        let _ = self.handle.take();
    }

    /// Closes this thread's OS `JoinHandle` without calling `join()`.
    ///
    /// Intended ONLY for a worker releasing its own handle right as it finishes so the OS frees
    /// the thread handle immediately on thread exit (without waiting for a later external reap).
    pub fn finish_self(mut self) {
        let _ = self.handle.take();
    }
}

impl<T> Drop for OwnedThread<T> {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

//! Per-type and category live-object counters (active in debug builds).
//!
//! Every RAII wrapper in `qx-win` increments its counter on acquisition and decrements it on
//! drop, enabling deterministic leak assertions in `cargo test`.

#[cfg(debug_assertions)]
use std::sync::atomic::{AtomicUsize, Ordering};

/// Snapshot of live wrapped OS resources at a point in time.
///
/// In release builds all fields are zero so wrappers incur zero atomic overhead.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LiveCounters {
    pub win_handles: usize,
    pub find_handles: usize,
    pub fonts: usize,
    pub brushes: usize,
    pub pens: usize,
    pub bitmaps: usize,
    pub regions: usize,
    pub mem_dcs: usize,
    pub window_dcs: usize,
    pub paint_dcs: usize,
    pub windows: usize,
    pub icons: usize,
    pub menus: usize,
    pub timers: usize,
    pub com_inits: usize,
    pub pidls: usize,
    pub threads: usize,
    pub watch_slots: usize,
    pub watch_pending_reads: usize,
}

impl LiveCounters {
    /// Total live kernel / find handles.
    pub const fn handles(&self) -> usize {
        self.win_handles + self.find_handles
    }

    /// Total live GDI objects and DCs.
    pub const fn gdi(&self) -> usize {
        self.fonts
            + self.brushes
            + self.pens
            + self.bitmaps
            + self.regions
            + self.mem_dcs
            + self.window_dcs
            + self.paint_dcs
    }

    /// Total live USER objects (windows, icons, menus, timers).
    pub const fn user(&self) -> usize {
        self.windows + self.icons + self.menus + self.timers
    }

    /// Total live COM initializations and PIDL allocations.
    pub const fn com(&self) -> usize {
        self.com_inits + self.pidls
    }

    /// Capture a snapshot of all live counters.
    pub fn snapshot() -> Self {
        #[cfg(debug_assertions)]
        {
            Self {
                win_handles: WIN_HANDLES.load(Ordering::Acquire),
                find_handles: FIND_HANDLES.load(Ordering::Acquire),
                fonts: FONTS.load(Ordering::Acquire),
                brushes: BRUSHES.load(Ordering::Acquire),
                pens: PENS.load(Ordering::Acquire),
                bitmaps: BITMAPS.load(Ordering::Acquire),
                regions: REGIONS.load(Ordering::Acquire),
                mem_dcs: MEM_DCS.load(Ordering::Acquire),
                window_dcs: WINDOW_DCS.load(Ordering::Acquire),
                paint_dcs: PAINT_DCS.load(Ordering::Acquire),
                windows: WINDOWS.load(Ordering::Acquire),
                icons: ICONS.load(Ordering::Acquire),
                menus: MENUS.load(Ordering::Acquire),
                timers: TIMERS.load(Ordering::Acquire),
                com_inits: COM_INITS.load(Ordering::Acquire),
                pidls: PIDLS.load(Ordering::Acquire),
                threads: THREADS.load(Ordering::Acquire),
                watch_slots: WATCH_SLOTS.load(Ordering::Acquire),
                watch_pending_reads: WATCH_PENDING_READS.load(Ordering::Acquire),
            }
        }
        #[cfg(not(debug_assertions))]
        {
            Self::default()
        }
    }
}

#[cfg(debug_assertions)]
pub(crate) static WIN_HANDLES: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static FIND_HANDLES: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static FONTS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static BRUSHES: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static PENS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static BITMAPS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static REGIONS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static MEM_DCS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static WINDOW_DCS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static PAINT_DCS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static WINDOWS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static ICONS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static MENUS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static TIMERS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static COM_INITS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static PIDLS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static THREADS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static WATCH_SLOTS: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
pub(crate) static WATCH_PENDING_READS: AtomicUsize = AtomicUsize::new(0);

#[cfg(debug_assertions)]
#[inline]
pub(crate) fn inc(counter: &AtomicUsize) {
    counter.fetch_add(1, Ordering::Relaxed);
}

#[cfg(debug_assertions)]
#[inline]
pub(crate) fn dec(counter: &AtomicUsize) {
    let prev = counter.fetch_sub(1, Ordering::Release);
    debug_assert!(prev > 0, "debug resource counter underflow");
}

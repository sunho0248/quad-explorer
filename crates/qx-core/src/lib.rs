//! Platform-UI-free core logic for quad-explorer: UTF-16 paths, folder listings,
//! cancellable I/O pool, IOCP change watcher, tabs, history, keyboard navigation,
//! 1-4 pane layout geometry, structured errors, and file logging.

#![deny(unsafe_code)]

#[cfg(all(feature = "test-hooks", not(debug_assertions)))]
compile_error!("the `test-hooks` feature is strictly forbidden in release builds");

pub mod error;
pub mod history;
pub mod io_pool;
pub mod layout;
pub mod listing;
pub mod logging;
pub mod nav;
pub mod path;
pub mod tabs;
pub mod watcher;

pub use error::{Error, Lang};
pub use history::NavHistory;
pub use io_pool::{CancelToken, IoPool, LoadEvent};
pub use layout::{LayoutGeometry, LayoutMode, PaneLayout, Rect, SplitterAxis, SplitterRect};
pub use listing::{DeltaUpdate, Entry, Listing, View};
pub use nav::{NavKey, TypeToFind, move_selection};
pub use path::WidePath;
pub use tabs::{
    ClosedTabHistory, MAX_CACHED_HIDDEN_TABS, MAX_CLOSED_TAB_HISTORY, PaneTabs, Tab,
    evict_excess_hidden_listings,
};
pub use watcher::{Watch, WatchEvent, WatchRegistrar, Watcher};

/// Process-wide lock shared by unit tests that snapshot global `qx_win::LiveCounters` or OS counts.
#[cfg(test)]
pub(crate) static TEST_COUNTER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

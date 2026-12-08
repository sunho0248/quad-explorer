//! Platform-UI-free core logic for quad-explorer: UTF-16 paths, folder listings,
//! cancellable I/O pool, 1-4 pane layout geometry, structured errors, and file logging.

#![deny(unsafe_code)]

pub mod error;
pub mod io_pool;
pub mod layout;
pub mod listing;
pub mod logging;
pub mod path;

pub use error::{Error, Lang};
pub use io_pool::{CancelToken, IoPool, LoadEvent};
pub use layout::{LayoutGeometry, LayoutMode, PaneLayout, Rect, SplitterAxis, SplitterRect};
pub use listing::{Entry, Listing, View};
pub use path::WidePath;

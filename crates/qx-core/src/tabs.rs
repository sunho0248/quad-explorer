//! Per-pane tab state, bounded closed-tab history (20), and bounded hidden-tab listing cache (32)
//! per docs/architecture.md §4.3.

use std::collections::VecDeque;

use crate::{Listing, NavHistory, View, WidePath};

/// Maximum closed-tab paths retained for reopen (docs/architecture.md §4.3).
pub const MAX_CLOSED_TAB_HISTORY: usize = 20;

/// Maximum hidden tabs that may keep their `Listing` in memory before oldest are evicted (§4.3).
pub const MAX_CACHED_HIDDEN_TABS: usize = 32;

/// One tab inside a pane.
#[derive(Debug, Clone)]
pub struct Tab {
    pub id: u64,
    pub path: WidePath,
    pub path_display: Vec<u16>,
    pub title: Vec<u16>,
    pub history: NavHistory,
    pub listing: Listing,
    pub view: View,
    pub listing_loaded: bool,
    pub error_text: Option<Vec<u16>>,
    pub selected_row: Option<usize>,
    pub selected_name: Option<Vec<u16>>,
    /// Sorted unique row indices when > 1 row is selected; empty for 0 or 1 selected row.
    pub multi_selected: Vec<usize>,
    /// Anchor row for Shift+Click / Shift+Arrow range selection.
    pub selection_anchor: Option<usize>,
    pub scroll_y: i32,
    pub last_used_seq: u64,
}

impl Tab {
    pub fn new(id: u64, path: WidePath, used_seq: u64) -> Self {
        let path_display = path.display_utf16();
        let title = path.leaf_name_utf16();
        Self {
            id,
            path,
            path_display,
            title,
            history: NavHistory::new(),
            listing: Listing::new(),
            view: View::default(),
            listing_loaded: false,
            error_text: None,
            selected_row: None,
            selected_name: None,
            multi_selected: Vec::new(),
            selection_anchor: None,
            scroll_y: 0,
            last_used_seq: used_seq,
        }
    }

    /// Returns `true` if `row` is selected (either as primary selection or inside multi-selection).
    #[inline]
    pub fn is_row_selected(&self, row: usize) -> bool {
        if self.multi_selected.is_empty() {
            self.selected_row == Some(row)
        } else {
            self.multi_selected.binary_search(&row).is_ok()
        }
    }

    /// Returns the number of selected rows.
    #[inline]
    pub fn selected_count(&self) -> usize {
        if !self.multi_selected.is_empty() {
            self.multi_selected.len()
        } else {
            usize::from(self.selected_row.is_some())
        }
    }

    /// Updates path metadata when navigating within this tab.
    pub fn set_path(&mut self, path: WidePath) {
        self.path_display = path.display_utf16();
        self.title = path.leaf_name_utf16();
        self.path = path;
    }

    /// Clears cached listing/view to reclaim memory when evicted as an excess hidden tab.
    pub fn evict_listing(&mut self) {
        self.listing = Listing::new();
        self.view.clear();
        self.listing_loaded = false;
        self.multi_selected.clear();
        self.selection_anchor = None;
    }
}

/// Ordered tab strip for a single pane (invariant: always contains at least 1 tab).
#[derive(Debug, Clone)]
pub struct PaneTabs {
    tabs: Vec<Tab>,
    active: usize,
}

impl PaneTabs {
    pub fn new(first_tab: Tab) -> Self {
        Self {
            tabs: vec![first_tab],
            active: 0,
        }
    }

    /// Constructs a tab strip from a non-empty list of tabs and clamps `active` into bounds.
    pub fn from_tabs(tabs: Vec<Tab>, active: usize) -> Option<Self> {
        if tabs.is_empty() {
            return None;
        }
        let active = active.min(tabs.len() - 1);
        Some(Self { tabs, active })
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    #[inline]
    pub fn active_index(&self) -> usize {
        self.active
    }

    #[inline]
    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    #[inline]
    pub fn tabs_mut(&mut self) -> &mut [Tab] {
        &mut self.tabs
    }

    #[inline]
    pub fn active_tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    #[inline]
    pub fn active_tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    /// Inserts a new tab immediately after the active tab and activates it.
    pub fn open_tab(&mut self, tab: Tab) -> usize {
        let insert_at = (self.active + 1).min(self.tabs.len());
        self.tabs.insert(insert_at, tab);
        self.active = insert_at;
        insert_at
    }

    /// Closes the tab at `index` if more than 1 tab exists, returning its path.
    pub fn close_tab(&mut self, index: usize) -> Option<WidePath> {
        if self.tabs.len() <= 1 || index >= self.tabs.len() {
            return None;
        }
        let removed = self.tabs.remove(index);
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        } else if index < self.active {
            self.active -= 1;
        }
        Some(removed.path)
    }

    /// Switches to `index`, updating `last_used_seq` and returning `true` if the active tab changed.
    pub fn select_tab(&mut self, index: usize, used_seq: u64) -> bool {
        if index >= self.tabs.len() {
            return false;
        }
        let changed = self.active != index;
        self.active = index;
        self.tabs[self.active].last_used_seq = used_seq;
        changed
    }

    /// Cycles to the next tab (wrapping around).
    pub fn next_tab(&mut self, used_seq: u64) -> bool {
        if self.tabs.len() <= 1 {
            return false;
        }
        let next = (self.active + 1) % self.tabs.len();
        self.select_tab(next, used_seq)
    }

    /// Cycles to the previous tab (wrapping around).
    pub fn prev_tab(&mut self, used_seq: u64) -> bool {
        if self.tabs.len() <= 1 {
            return false;
        }
        let prev = if self.active == 0 {
            self.tabs.len() - 1
        } else {
            self.active - 1
        };
        self.select_tab(prev, used_seq)
    }
}

/// Bounded FIFO/LIFO history of recently closed tabs (max 20 per docs/architecture.md §4.3).
#[derive(Debug, Default, Clone)]
pub struct ClosedTabHistory {
    paths: VecDeque<WidePath>,
}

impl ClosedTabHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, path: WidePath) {
        if self.paths.len() >= MAX_CLOSED_TAB_HISTORY {
            self.paths.pop_front();
        }
        self.paths.push_back(path);
    }

    pub fn pop(&mut self) -> Option<WidePath> {
        self.paths.pop_back()
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
}

/// Evicts cached listings from the least-recently-used hidden tabs whenever the number of hidden
/// tabs holding loaded listings exceeds `max_hidden` (default `MAX_CACHED_HIDDEN_TABS = 32`).
///
/// Active tabs of visible panes (`pane_idx < visible_pane_count && tab_idx == active`) are never
/// evicted.
pub fn evict_excess_hidden_listings(
    panes: &mut [&mut PaneTabs],
    visible_pane_count: usize,
    max_hidden: usize,
) -> usize {
    let mut candidates: Vec<(u64, usize, usize)> = Vec::new();
    for (p_idx, pane_tabs) in panes.iter().enumerate() {
        let active = pane_tabs.active_index();
        for (t_idx, tab) in pane_tabs.tabs().iter().enumerate() {
            let is_visible_active = p_idx < visible_pane_count && t_idx == active;
            if !is_visible_active && tab.listing_loaded {
                candidates.push((tab.last_used_seq, p_idx, t_idx));
            }
        }
    }
    if candidates.len() <= max_hidden {
        return 0;
    }
    candidates.sort_unstable_by_key(|&(seq, _, _)| seq);
    let to_evict = candidates.len() - max_hidden;
    for &(_, p_idx, t_idx) in &candidates[..to_evict] {
        panes[p_idx].tabs_mut()[t_idx].evict_listing();
    }
    to_evict
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(name: &str) -> WidePath {
        WidePath::from_str_path(&format!("C:\\{name}")).unwrap()
    }

    #[test]
    fn open_switch_close_tabs_and_keep_at_least_one() {
        let mut pt = PaneTabs::new(Tab::new(1, p("a"), 1));
        assert_eq!(pt.len(), 1);
        assert!(pt.close_tab(0).is_none());

        pt.open_tab(Tab::new(2, p("b"), 2));
        pt.open_tab(Tab::new(3, p("c"), 3));
        assert_eq!(pt.len(), 3);
        assert_eq!(pt.active_index(), 2);
        assert_eq!(pt.active_tab().path, p("c"));

        assert!(pt.next_tab(4));
        assert_eq!(pt.active_index(), 0);
        assert!(pt.prev_tab(5));
        assert_eq!(pt.active_index(), 2);

        let closed = pt.close_tab(1).unwrap();
        assert_eq!(closed, p("b"));
        assert_eq!(pt.active_index(), 1);
        assert_eq!(pt.active_tab().path, p("c"));
    }

    #[test]
    fn closed_tab_history_is_capped_at_20() {
        let mut hist = ClosedTabHistory::new();
        for i in 0..35 {
            hist.push(p(&format!("t{i}")));
        }
        assert_eq!(hist.len(), MAX_CLOSED_TAB_HISTORY);
        assert_eq!(hist.pop().unwrap(), p("t34"));
    }

    #[test]
    fn hidden_tab_eviction_keeps_newest_32_and_never_evicts_active() {
        let mut pt = PaneTabs::new(Tab::new(1, p("active"), 1));
        pt.active_tab_mut().listing_loaded = true;
        for i in 2..=45u64 {
            let mut t = Tab::new(i, p(&format!("tab_{i}")), i);
            let name: Vec<u16> = format!("file_{i}.txt").encode_utf16().collect();
            t.listing.push(&name, 10, 0, 0x20);
            t.view = View::identity(1);
            t.listing_loaded = true;
            pt.open_tab(t);
        }
        // Select tab 0 as active; 44 hidden tabs remain loaded.
        pt.select_tab(0, 100);
        let evicted = evict_excess_hidden_listings(&mut [&mut pt], 1, MAX_CACHED_HIDDEN_TABS);
        assert_eq!(evicted, 44 - MAX_CACHED_HIDDEN_TABS);
        assert!(pt.active_tab().listing_loaded);
        let remaining_hidden = pt
            .tabs()
            .iter()
            .skip(1)
            .filter(|t| t.listing_loaded)
            .count();
        assert_eq!(remaining_hidden, MAX_CACHED_HIDDEN_TABS);
    }
}

//! Bounded per-tab Back/Forward navigation history (docs/architecture.md §4.3 & §6).

use std::collections::VecDeque;

use crate::WidePath;

/// Maximum back/forward history entries retained per tab (docs/architecture.md §4.3).
pub const MAX_HISTORY: usize = 100;

/// Per-tab Back/Forward navigation stacks capped at `MAX_HISTORY`.
#[derive(Debug, Default, Clone)]
pub struct NavHistory {
    back: VecDeque<WidePath>,
    forward: Vec<WidePath>,
}

impl NavHistory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records `leaving` before navigating to a new location and clears forward history.
    pub fn push(&mut self, leaving: WidePath) {
        if self.back.len() >= MAX_HISTORY {
            self.back.pop_front();
        }
        self.back.push_back(leaving);
        self.forward.clear();
    }

    /// Pops the previous location from the back stack and pushes `current` onto the forward stack.
    pub fn go_back(&mut self, current: WidePath) -> Option<WidePath> {
        let target = self.back.pop_back()?;
        if self.forward.len() >= MAX_HISTORY {
            self.forward.remove(0);
        }
        self.forward.push(current);
        Some(target)
    }

    /// Pops the next location from the forward stack and pushes `current` onto the back stack.
    pub fn go_forward(&mut self, current: WidePath) -> Option<WidePath> {
        let target = self.forward.pop()?;
        if self.back.len() >= MAX_HISTORY {
            self.back.pop_front();
        }
        self.back.push_back(current);
        Some(target)
    }

    #[inline]
    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    #[inline]
    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    #[inline]
    pub fn back_len(&self) -> usize {
        self.back.len()
    }

    #[inline]
    pub fn forward_len(&self) -> usize {
        self.forward.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(name: &str) -> WidePath {
        WidePath::from_str_path(&format!("C:\\{name}")).unwrap()
    }

    #[test]
    fn back_forward_and_branch_clear() {
        let mut h = NavHistory::new();
        assert!(!h.can_go_back());
        assert!(!h.can_go_forward());

        let mut cur = p("a");
        h.push(cur);
        cur = p("b");
        h.push(cur);
        cur = p("c");

        assert!(h.can_go_back());
        assert!(!h.can_go_forward());

        cur = h.go_back(cur).unwrap();
        assert_eq!(cur, p("b"));
        assert!(h.can_go_forward());

        cur = h.go_back(cur).unwrap();
        assert_eq!(cur, p("a"));
        assert!(!h.can_go_back());

        cur = h.go_forward(cur).unwrap();
        assert_eq!(cur, p("b"));

        // Navigating to a new path clears forward stack.
        h.push(cur);
        cur = p("d");
        assert!(!h.can_go_forward());
        assert_eq!(h.go_back(cur).unwrap(), p("b"));
    }

    #[test]
    fn back_stack_is_capped_at_max_history() {
        let mut h = NavHistory::new();
        for i in 0..(MAX_HISTORY + 25) {
            h.push(p(&format!("dir_{i}")));
        }
        assert_eq!(h.back_len(), MAX_HISTORY);

        let mut popped = Vec::new();
        let mut cur = p("end");
        while let Some(prev) = h.go_back(cur) {
            popped.push(prev.clone());
            cur = prev;
        }
        assert_eq!(popped.len(), MAX_HISTORY);
        assert_eq!(
            popped.first().unwrap(),
            &p(&format!("dir_{}", MAX_HISTORY + 24))
        );
        assert_eq!(popped.last().unwrap(), &p("dir_25"));
    }
}

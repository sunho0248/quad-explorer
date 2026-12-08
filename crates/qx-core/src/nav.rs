//! Pure-Rust keyboard selection movement and NFC-normalized type-to-find (docs/architecture.md §1.2 & §2.5).

use std::time::{Duration, Instant};

use qx_win::text::{normalize_nfc, starts_with_ignore_case_nfc};

use crate::{Listing, View};

/// Default inactivity window before type-to-find resets its prefix buffer.
pub const TYPE_TO_FIND_TIMEOUT: Duration = Duration::from_millis(1000);

/// List cursor navigation keys handled in pure Rust.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavKey {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

/// Computes the next selected row index for a list navigation key, or `None` if the list is empty.
pub fn move_selection(
    current: Option<usize>,
    count: usize,
    page_rows: usize,
    key: NavKey,
) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let last = count - 1;
    let page = page_rows.max(1);
    Some(match key {
        NavKey::Down => current.map_or(0, |r| (r + 1).min(last)),
        NavKey::Up => current.map_or(0, |r| r.saturating_sub(1)),
        NavKey::PageDown => current.map_or(0, |r| (r + page).min(last)),
        NavKey::PageUp => current.map_or(0, |r| r.saturating_sub(page)),
        NavKey::Home => 0,
        NavKey::End => last,
    })
}

/// Incremental type-to-find matcher with timeout reset and NFC-normalized case-insensitive prefix matching.
///
/// Uses `Instant` comparisons on keypress (zero background timers -> 0% idle CPU).
#[derive(Debug, Clone)]
pub struct TypeToFind {
    raw_query: Vec<u16>,
    nfc_query: Vec<u16>,
    last_input: Option<Instant>,
    timeout: Duration,
}

impl Default for TypeToFind {
    fn default() -> Self {
        Self::new(TYPE_TO_FIND_TIMEOUT)
    }
}

impl TypeToFind {
    pub fn new(timeout: Duration) -> Self {
        Self {
            raw_query: Vec::new(),
            nfc_query: Vec::new(),
            last_input: None,
            timeout,
        }
    }

    pub fn clear(&mut self) {
        self.raw_query.clear();
        self.nfc_query.clear();
        self.last_input = None;
    }

    pub fn query(&self) -> &[u16] {
        &self.nfc_query
    }

    /// Feeds a UTF-16 code unit from `WM_CHAR` and returns the matched view row index, if any.
    ///
    /// Ignores control characters (`< 0x20` and `0x7F`). Repeatedly typing the same single
    /// character cycles through matching rows starting after `current_row`.
    pub fn push_char(
        &mut self,
        ch: u16,
        now: Instant,
        listing: &Listing,
        view: &View,
        current_row: Option<usize>,
    ) -> Option<usize> {
        if ch < 0x20 || ch == 0x7F {
            return None;
        }
        if let Some(prev) = self.last_input
            && now.saturating_duration_since(prev) > self.timeout
        {
            self.raw_query.clear();
            self.nfc_query.clear();
        }
        self.last_input = Some(now);

        // If the user presses the exact same single character again (e.g. 'a', 'a'),
        // cycle to the next matching item starting after `current_row`.
        let single_char_cycle =
            self.raw_query.len() == 1 && qx_win::text::equals_ignore_case(&self.raw_query, &[ch]);
        if !single_char_cycle {
            self.raw_query.push(ch);
            self.nfc_query = normalize_nfc(&self.raw_query);
        }

        let count = view.len();
        if count == 0 || self.nfc_query.is_empty() {
            return None;
        }

        let start = if single_char_cycle {
            current_row.map_or(0, |r| (r + 1) % count)
        } else {
            current_row.unwrap_or(0) % count
        };

        for offset in 0..count {
            let row = (start + offset) % count;
            if let Some(entry_idx) = view.entry_index(row)
                && let Some(entry) = listing.get(entry_idx)
                && starts_with_ignore_case_nfc(listing.name_utf16(entry), &self.nfc_query)
            {
                return Some(row);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_listing(names: &[&str]) -> (Listing, View) {
        let mut listing = Listing::new();
        for name in names {
            let w: Vec<u16> = name.encode_utf16().collect();
            listing.push(&w, 0, 0, 0x20);
        }
        let view = View::identity(listing.len());
        (listing, view)
    }

    #[test]
    fn move_selection_handles_all_keys_and_bounds() {
        assert_eq!(move_selection(None, 0, 10, NavKey::Down), None);
        assert_eq!(move_selection(None, 5, 10, NavKey::Down), Some(0));
        assert_eq!(move_selection(Some(0), 5, 10, NavKey::Up), Some(0));
        assert_eq!(move_selection(Some(2), 5, 10, NavKey::Down), Some(3));
        assert_eq!(move_selection(Some(4), 5, 10, NavKey::Down), Some(4));
        assert_eq!(move_selection(Some(2), 5, 10, NavKey::Home), Some(0));
        assert_eq!(move_selection(Some(2), 5, 10, NavKey::End), Some(4));
        assert_eq!(move_selection(Some(1), 50, 10, NavKey::PageDown), Some(11));
        assert_eq!(move_selection(Some(11), 50, 10, NavKey::PageUp), Some(1));
    }

    #[test]
    fn type_to_find_matches_ascii_cycles_and_resets_after_timeout() {
        let (listing, view) = make_listing(&["alpha.txt", "apple.txt", "beta.txt", "README.md"]);
        let mut ttf = TypeToFind::new(Duration::from_millis(500));
        let t0 = Instant::now();

        // Typing 'a' selects row 0 ("alpha.txt").
        let r0 = ttf.push_char(b'a' as u16, t0, &listing, &view, None);
        assert_eq!(r0, Some(0));

        // Typing 'a' again cycles to row 1 ("apple.txt").
        let r1 = ttf.push_char(
            b'a' as u16,
            t0 + Duration::from_millis(100),
            &listing,
            &view,
            r0,
        );
        assert_eq!(r1, Some(1));

        // Typing 'a' a third time wraps back to row 0.
        let r2 = ttf.push_char(
            b'a' as u16,
            t0 + Duration::from_millis(200),
            &listing,
            &view,
            r1,
        );
        assert_eq!(r2, Some(0));

        // After timeout, typing "re" selects "README.md" (case-insensitive).
        let t1 = t0 + Duration::from_secs(2);
        let r3 = ttf.push_char(b'r' as u16, t1, &listing, &view, r2);
        assert_eq!(r3, Some(3));
        let r4 = ttf.push_char(
            b'e' as u16,
            t1 + Duration::from_millis(50),
            &listing,
            &view,
            r3,
        );
        assert_eq!(r4, Some(3));
    }

    #[test]
    fn type_to_find_matches_nfd_korean_with_nfc_input() {
        // Decomposed Hangul (NFD) as returned by macOS NAS shares.
        let nfd_korean = "\u{1112}\u{1161}\u{11AB}\u{1100}\u{1173}\u{11AF}_문서.txt";
        let (listing, view) = make_listing(&["alpha.txt", nfd_korean, "zeta.txt"]);
        let mut ttf = TypeToFind::default();
        let t0 = Instant::now();

        let han = "한".encode_utf16().next().unwrap();
        let geul = "글".encode_utf16().next().unwrap();
        let r0 = ttf.push_char(han, t0, &listing, &view, Some(0));
        assert_eq!(r0, Some(1));
        let r1 = ttf.push_char(geul, t0 + Duration::from_millis(50), &listing, &view, r0);
        assert_eq!(r1, Some(1));
    }
}

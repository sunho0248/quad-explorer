//! Compact arena-backed folder listing and pane view model (docs/architecture.md §2.1 & B9).

/// Win32 `FILE_ATTRIBUTE_DIRECTORY` bit.
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

/// Single directory entry referencing slices in `Listing`'s UTF-16 name and sort-key arenas.
///
/// No per-entry heap allocation: 32 bytes per entry plus its UTF-16 name in the shared arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub name_offset: u32,
    pub name_len: u16,
    pub key_len: u16,
    pub key_offset: u32,
    pub attrs: u32,
    pub size: u64,
    pub mtime: i64,
}

impl Entry {
    #[inline]
    pub const fn is_dir(&self) -> bool {
        (self.attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
    }
}

/// Single delta update for a changed filename inside a watched directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaUpdate {
    pub name: Vec<u16>,
    pub stat: Option<qx_win::fs::EntryStat>,
}

/// Arena-backed folder listing holding all entries and UTF-16 names in contiguous buffers.
#[derive(Debug, Default, Clone)]
pub struct Listing {
    entries: Vec<Entry>,
    names: Vec<u16>,
    keys: Vec<u8>,
}

impl Listing {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(entries: usize, name_units: usize) -> Self {
        Self {
            entries: Vec::with_capacity(entries),
            names: Vec::with_capacity(name_units),
            keys: Vec::new(),
        }
    }

    /// Appends an entry whose UTF-16 name is copied into the contiguous name arena.
    pub fn push(&mut self, name_utf16: &[u16], size: u64, mtime: i64, attrs: u32) {
        let Ok(name_offset) = u32::try_from(self.names.len()) else {
            return;
        };
        let name_len = u16::try_from(name_utf16.len()).unwrap_or(u16::MAX);
        self.names
            .extend_from_slice(&name_utf16[..name_len as usize]);
        self.entries.push(Entry {
            name_offset,
            name_len,
            key_len: 0,
            key_offset: 0,
            attrs,
            size,
            mtime,
        });
    }

    /// Appends all entries from another listing chunk (used for incremental big-folder loads).
    pub fn extend_from_chunk(&mut self, chunk: &Listing) {
        self.entries.reserve(chunk.entries.len());
        self.names.reserve(chunk.names.len());
        self.keys.reserve(chunk.keys.len());
        let name_base = self.names.len();
        let key_base = self.keys.len();
        self.names.extend_from_slice(&chunk.names);
        self.keys.extend_from_slice(&chunk.keys);
        for &e in &chunk.entries {
            let Ok(name_offset) = u32::try_from(name_base + e.name_offset as usize) else {
                break;
            };
            let key_offset = u32::try_from(key_base + e.key_offset as usize).unwrap_or(0);
            self.entries.push(Entry {
                name_offset,
                key_offset,
                ..e
            });
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.names.clear();
        self.keys.clear();
    }

    /// Trims excess vector capacity after batch enumeration completes to minimize idle private bytes.
    pub fn shrink_to_fit(&mut self) {
        self.entries.shrink_to_fit();
        self.names.shrink_to_fit();
        self.keys.shrink_to_fit();
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub fn get(&self, index: usize) -> Option<&Entry> {
        self.entries.get(index)
    }

    /// Returns the UTF-16 name slice for `entry`, or empty if out of range.
    #[inline]
    pub fn name_utf16(&self, entry: &Entry) -> &[u16] {
        let start = entry.name_offset as usize;
        let end = start.saturating_add(entry.name_len as usize);
        self.names.get(start..end).unwrap_or(&[])
    }

    /// Total heap bytes currently allocated by this listing (entries + names + sort keys).
    pub fn allocated_bytes(&self) -> usize {
        self.entries.capacity() * size_of::<Entry>()
            + self.names.capacity() * size_of::<u16>()
            + self.keys.capacity() * size_of::<u8>()
    }

    /// Exact payload bytes excluding UTF-16 name storage (for budget B9: ≤ 150 bytes/entry).
    pub fn non_name_bytes(&self) -> usize {
        self.entries.len() * size_of::<Entry>() + self.keys.len()
    }

    /// Finds an entry's index by case-insensitive UTF-16 name match.
    pub fn find_index_by_name(&self, name_utf16: &[u16]) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| qx_win::text::equals_ignore_case(self.name_utf16(e), name_utf16))
    }

    /// Applies a watcher delta batch of `DeltaUpdate`s:
    /// - `Some(stat)` updates an existing entry in place or appends a new entry.
    /// - `None` marks the entry removed and compacts the name arena so deleted bytes never leak.
    ///
    /// Returns `true` if any entry was added, modified, or removed.
    pub fn apply_delta(&mut self, updates: &[DeltaUpdate]) -> bool {
        if updates.is_empty() {
            return false;
        }
        let mut changed = false;
        let mut needs_compact = false;
        let mut removed_mask: Option<Vec<bool>> = None;

        for upd in updates {
            let existing = self.find_index_by_name(&upd.name);
            match (existing, upd.stat) {
                (Some(idx), Some(st)) => {
                    if let Some(mask) = removed_mask.as_mut() {
                        mask[idx] = false;
                    }
                    let spelling_changed =
                        self.name_utf16(&self.entries[idx]) != upd.name.as_slice();
                    if spelling_changed {
                        let new_len = u16::try_from(upd.name.len()).unwrap_or(u16::MAX);
                        if let Ok(new_off) = u32::try_from(self.names.len()) {
                            self.names.extend_from_slice(&upd.name[..new_len as usize]);
                            self.entries[idx].name_offset = new_off;
                            self.entries[idx].name_len = new_len;
                            needs_compact = true;
                            changed = true;
                        }
                    }
                    let e = &mut self.entries[idx];
                    if e.size != st.size || e.mtime != st.mtime || e.attrs != st.attrs {
                        e.size = st.size;
                        e.mtime = st.mtime;
                        e.attrs = st.attrs;
                        changed = true;
                    }
                }
                (None, Some(st)) => {
                    self.push(&upd.name, st.size, st.mtime, st.attrs);
                    if let Some(mask) = removed_mask.as_mut() {
                        mask.push(false);
                    }
                    changed = true;
                }
                (Some(idx), None) => {
                    let mask = removed_mask.get_or_insert_with(|| vec![false; self.entries.len()]);
                    if !mask[idx] {
                        mask[idx] = true;
                        changed = true;
                    }
                }
                (None, None) => {}
            }
        }

        let has_removals = removed_mask.as_ref().is_some_and(|m| m.iter().any(|&r| r));
        if has_removals || needs_compact {
            let kept = match &removed_mask {
                Some(mask) => mask.iter().filter(|&&r| !r).count(),
                None => self.entries.len(),
            };
            let mut compacted = Listing::with_capacity(kept, self.names.len());
            for (i, e) in self.entries.iter().enumerate() {
                if removed_mask.as_ref().is_none_or(|m| !m[i]) {
                    compacted.push(self.name_utf16(e), e.size, e.mtime, e.attrs);
                }
            }
            *self = compacted;
        }

        changed
    }
}

/// Ordered index view into a `Listing` (`Vec<u32>`).
///
/// Sorting and filtering in later PRs reorder `View` without mutating `Listing`.
#[derive(Debug, Default, Clone)]
pub struct View {
    indices: Vec<u32>,
}

impl View {
    pub fn identity(len: usize) -> Self {
        let count = u32::try_from(len).unwrap_or(u32::MAX);
        Self {
            indices: (0..count).collect(),
        }
    }

    pub fn extend_identity(&mut self, old_len: usize, new_len: usize) {
        if new_len <= old_len {
            return;
        }
        self.indices.reserve(new_len - old_len);
        for i in old_len..new_len {
            if let Ok(idx) = u32::try_from(i) {
                self.indices.push(idx);
            }
        }
    }

    pub fn clear(&mut self) {
        self.indices.clear();
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.indices.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }

    #[inline]
    pub fn entry_index(&self, row: usize) -> Option<usize> {
        self.indices.get(row).map(|&idx| idx as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_size_and_budget_b9() {
        // docs/architecture.md §2.1 & B9: <= 150 bytes per entry excluding the name.
        assert!(size_of::<Entry>() <= 40);

        let mut listing = Listing::with_capacity(10_000, 10_000 * 24);
        let sample_name: Vec<u16> = "보고서_00001_최종.xlsx".encode_utf16().collect();
        for i in 0..10_000u64 {
            listing.push(&sample_name, i * 1024, 133_500_000_000_000_000, 0x20);
        }
        assert_eq!(listing.len(), 10_000);
        let bytes_per_entry = listing.non_name_bytes() / listing.len();
        assert!(
            bytes_per_entry <= 150,
            "B9 violated: {bytes_per_entry} bytes/entry > 150"
        );

        let view = View::identity(listing.len());
        let first_idx = view.entry_index(0).unwrap();
        let entry = listing.get(first_idx).unwrap();
        assert_eq!(listing.name_utf16(entry), sample_name.as_slice());
    }

    #[test]
    fn apply_delta_adds_updates_removes_and_compacts_arena() {
        let mut listing = Listing::new();
        let a: Vec<u16> = "alpha.txt".encode_utf16().collect();
        let b: Vec<u16> = "beta.txt".encode_utf16().collect();
        let c: Vec<u16> = "gamma.txt".encode_utf16().collect();
        listing.push(&a, 10, 100, 0x20);
        listing.push(&b, 20, 200, 0x20);

        // Update beta, add gamma, delete alpha.
        let changed = listing.apply_delta(&[
            DeltaUpdate {
                name: b.clone(),
                stat: Some(qx_win::fs::EntryStat {
                    size: 200,
                    mtime: 250,
                    attrs: 0x20,
                }),
            },
            DeltaUpdate {
                name: c.clone(),
                stat: Some(qx_win::fs::EntryStat {
                    size: 30,
                    mtime: 300,
                    attrs: 0x10,
                }),
            },
            DeltaUpdate {
                name: a.clone(),
                stat: None,
            },
        ]);
        assert!(changed);
        assert_eq!(listing.len(), 2);
        assert!(listing.find_index_by_name(&a).is_none());
        let b_idx = listing.find_index_by_name(&b).unwrap();
        assert_eq!(listing.get(b_idx).unwrap().size, 200);
        let c_idx = listing.find_index_by_name(&c).unwrap();
        assert!(listing.get(c_idx).unwrap().is_dir());
        // Name arena was compacted: only beta + gamma code units remain.
        assert_eq!(listing.names.len(), b.len() + c.len());

        // Case-only rename: "beta.txt" -> "BETA.txt" updates displayed spelling & compacts arena.
        let b_upper: Vec<u16> = "BETA.txt".encode_utf16().collect();
        let renamed = listing.apply_delta(&[DeltaUpdate {
            name: b_upper.clone(),
            stat: Some(qx_win::fs::EntryStat {
                size: 200,
                mtime: 250,
                attrs: 0x20,
            }),
        }]);
        assert!(renamed);
        let idx = listing.find_index_by_name(&b).unwrap();
        assert_eq!(
            listing.name_utf16(listing.get(idx).unwrap()),
            b_upper.as_slice()
        );
        assert_eq!(listing.names.len(), b_upper.len() + c.len());
    }
}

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
    /// The folder's final path (links resolved on the opened handle, verbatim `\\?\X:\...`) when
    /// it was verified to be on a local volume; `None` if remote or unknown. Per-file icon lookups
    /// are built from this path only, never from the address-bar path.
    pub local_dir: Option<Vec<u16>>,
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
            local_dir: None,
        }
    }

    /// Appends an entry whose UTF-16 name is copied into the name arena and whose natural sort key
    /// (`LCMapStringEx`, §2.3) is built into the key arena. Called on I/O workers during
    /// enumeration, so the UI thread only sorts indices.
    pub fn push(&mut self, name_utf16: &[u16], size: u64, mtime: i64, attrs: u32) {
        let name_len = u16::try_from(name_utf16.len()).unwrap_or(u16::MAX);
        let name = &name_utf16[..name_len as usize];
        let key_start = self.keys.len();
        qx_win::text::append_sort_key(name, &mut self.keys);
        if !self.push_entry(name, key_start, size, mtime, attrs) {
            self.keys.truncate(key_start);
        }
    }

    /// Appends an entry whose sort key bytes are already at `keys[key_start..]`.
    fn push_entry(
        &mut self,
        name: &[u16],
        key_start: usize,
        size: u64,
        mtime: i64,
        attrs: u32,
    ) -> bool {
        let (Ok(name_offset), Ok(key_offset)) =
            (u32::try_from(self.names.len()), u32::try_from(key_start))
        else {
            return false;
        };
        let key_len = u16::try_from(self.keys.len() - key_start).unwrap_or(0);
        self.keys.truncate(key_start + key_len as usize);
        self.names.extend_from_slice(name);
        self.entries.push(Entry {
            name_offset,
            name_len: name.len() as u16,
            key_len,
            key_offset,
            attrs,
            size,
            mtime,
        });
        true
    }

    /// Appends all entries from another listing chunk (used for incremental big-folder loads).
    pub fn extend_from_chunk(&mut self, chunk: &Listing) {
        self.extend_from_chunk_inner(chunk, false);
    }

    /// Appends the final chunk of a streamed load using exact reservation so the arena does not
    /// double capacity only to immediately shrink back down.
    pub fn extend_from_final_chunk(&mut self, chunk: &Listing) {
        self.extend_from_chunk_inner(chunk, true);
    }

    fn extend_from_chunk_inner(&mut self, chunk: &Listing, exact: bool) {
        if exact {
            self.entries.reserve_exact(chunk.entries.len());
            self.names.reserve_exact(chunk.names.len());
            self.keys.reserve_exact(chunk.keys.len());
        } else {
            self.entries.reserve(chunk.entries.len());
            self.names.reserve(chunk.names.len());
            self.keys.reserve(chunk.keys.len());
        }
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

    /// Returns the sort key bytes for `entry` (compare with `memcmp`), or empty if out of range.
    #[inline]
    pub fn key_bytes(&self, entry: &Entry) -> &[u8] {
        let start = entry.key_offset as usize;
        let end = start.saturating_add(entry.key_len as usize);
        self.keys.get(start..end).unwrap_or(&[])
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
            compacted.keys.reserve(self.keys.len());
            for (i, e) in self.entries.iter().enumerate() {
                if removed_mask.as_ref().is_none_or(|m| !m[i]) {
                    let key_start = compacted.keys.len();
                    compacted.keys.extend_from_slice(self.key_bytes(e));
                    compacted.push_entry(self.name_utf16(e), key_start, e.size, e.mtime, e.attrs);
                }
            }
            compacted.local_dir = self.local_dir.take();
            *self = compacted;
        }

        changed
    }
}

/// Ordered index view into a `Listing`: the rows a pane shows, sorted by `SortSpec` (§2.1, §2.3).
///
/// `name_order` keeps every entry in natural name order (sort key, then raw name, then index, so
/// the order is total). Other columns sort on plain integers and break ties by the position in
/// `name_order`, so every sort is stable and deterministic without comparing keys again.
#[derive(Debug, Default, Clone)]
pub struct View {
    indices: Vec<u32>,
    name_order: Vec<u32>,
    spec: SortSpec,
}

impl View {
    /// Builds a view of every entry in `listing`, sorted by `spec`.
    pub fn sorted(listing: &Listing, spec: SortSpec) -> Self {
        let mut v = Self {
            spec,
            ..Self::default()
        };
        v.rebuild(listing);
        v
    }

    /// Creates an empty view pre-configured with `spec` (used when restoring a saved tab).
    pub fn with_spec(spec: SortSpec) -> Self {
        Self {
            spec,
            ..Self::default()
        }
    }

    /// Unsorted view in listing order (for tests and callers that sort later).
    pub fn identity(len: usize) -> Self {
        let count = u32::try_from(len).unwrap_or(u32::MAX);
        Self {
            indices: (0..count).collect(),
            name_order: (0..count).collect(),
            spec: SortSpec::default(),
        }
    }

    /// Re-sorts every entry from scratch (after a listing was replaced or compacted).
    pub fn rebuild(&mut self, listing: &Listing) {
        let count = u32::try_from(listing.len()).unwrap_or(u32::MAX);
        self.name_order.clear();
        self.name_order.extend(0..count);
        self.name_order
            .sort_unstable_by(|&a, &b| cmp_name(listing, a, b));
        self.derive(listing);
    }

    /// Merges entries `old_len..listing.len()` (a freshly appended batch) into the sorted view:
    /// the batch is sorted on its own, then merged in O(n), so the list stays sorted while a big
    /// folder loads and already-visible rows keep their relative order.
    pub fn append(&mut self, listing: &Listing, old_len: usize) {
        let (Ok(start), Ok(end)) = (u32::try_from(old_len), u32::try_from(listing.len())) else {
            return;
        };
        if end <= start {
            return;
        }
        let mut batch: Vec<u32> = (start..end).collect();
        batch.sort_unstable_by(|&a, &b| cmp_name(listing, a, b));
        let old = std::mem::take(&mut self.name_order);
        let mut merged = Vec::with_capacity(old.len() + batch.len());
        let (mut i, mut j) = (0, 0);
        while i < old.len() && j < batch.len() {
            if cmp_name(listing, batch[j], old[i]).is_lt() {
                merged.push(batch[j]);
                j += 1;
            } else {
                merged.push(old[i]);
                i += 1;
            }
        }
        merged.extend_from_slice(&old[i..]);
        merged.extend_from_slice(&batch[j..]);
        self.name_order = merged;
        self.derive(listing);
    }

    /// Changes the sort column/direction without re-comparing names.
    pub fn set_sort(&mut self, listing: &Listing, spec: SortSpec) {
        self.spec = spec;
        self.derive(listing);
    }

    #[inline]
    pub fn spec(&self) -> SortSpec {
        self.spec
    }

    /// Recomputes `indices` from `name_order` for the current `spec`. Folders always come first.
    fn derive(&mut self, listing: &Listing) {
        self.indices.clear();
        self.indices.reserve(self.name_order.len());
        let desc = self.spec.descending;
        let is_dir = |idx: u32| listing.get(idx as usize).is_some_and(Entry::is_dir);
        if self.spec.column == SortColumn::Name {
            for want_dir in [true, false] {
                let group = self
                    .name_order
                    .iter()
                    .copied()
                    .filter(|&i| is_dir(i) == want_dir);
                if desc {
                    let start = self.indices.len();
                    self.indices.extend(group);
                    self.indices[start..].reverse();
                } else {
                    self.indices.extend(group);
                }
            }
            return;
        }
        // (files after folders: 1 bit) (column value: 64 bits) (name position: 32 bits).
        let mut keys: Vec<u128> = Vec::with_capacity(self.name_order.len());
        for (pos, &idx) in self.name_order.iter().enumerate() {
            let Some(e) = listing.get(idx as usize) else {
                continue;
            };
            let dir = e.is_dir();
            let primary = match self.spec.column {
                SortColumn::Name => 0,
                SortColumn::Size if dir => 0,
                SortColumn::Size => e.size,
                SortColumn::Modified => (e.mtime as u64) ^ (1 << 63),
                SortColumn::Type if dir => 0,
                SortColumn::Type => packed_extension(listing.name_utf16(e)),
            };
            let primary = if desc { !primary } else { primary };
            keys.push((u128::from(!dir) << 127) | (u128::from(primary) << 32) | pos as u128);
        }
        keys.sort_unstable();
        if self.spec.column == SortColumn::Type {
            // The packed key holds 4 units; files tied on it are ordered by the whole extension.
            let ext_of = |k: u128| {
                let idx = self.name_order[(k as u32) as usize];
                listing
                    .get(idx as usize)
                    .map_or(&[][..], |e| extension(listing.name_utf16(e)))
            };
            let mut start = 0;
            while start < keys.len() {
                let group = keys[start] >> 32;
                let end = start
                    + keys[start..]
                        .iter()
                        .take_while(|&&k| k >> 32 == group)
                        .count();
                let files = keys[start] >> 127 == 1;
                if files && end - start > 1 && keys[start..end].iter().any(|&k| ext_of(k).len() > 4)
                {
                    keys[start..end].sort_unstable_by(|&a, &b| {
                        let o = cmp_extension(ext_of(a), ext_of(b));
                        (if desc { o.reverse() } else { o }).then((a as u32).cmp(&(b as u32)))
                    });
                }
                start = end;
            }
        }
        self.indices
            .extend(keys.iter().map(|&k| self.name_order[(k as u32) as usize]));
    }

    /// Clears rows but keeps the sort spec (so a reload shows the same order).
    pub fn clear(&mut self) {
        self.indices.clear();
        self.name_order.clear();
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

    /// Returns the row showing listing entry `entry_idx` (linear scan).
    pub fn row_of_entry(&self, entry_idx: usize) -> Option<usize> {
        let target = u32::try_from(entry_idx).ok()?;
        self.indices.iter().position(|&i| i == target)
    }
}

/// Columns a pane can sort by (§2.3).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SortColumn {
    #[default]
    Name,
    Size,
    Modified,
    Type,
}

impl SortColumn {
    pub const ALL: [SortColumn; 4] = [Self::Name, Self::Size, Self::Modified, Self::Type];
}

/// Sort column plus direction. Folders stay first in both directions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SortSpec {
    pub column: SortColumn,
    pub descending: bool,
}

impl SortSpec {
    /// Header-click behavior: the same column flips direction, a new column starts ascending.
    pub fn clicked(self, column: SortColumn) -> Self {
        if self.column == column {
            Self {
                column,
                descending: !self.descending,
            }
        } else {
            Self {
                column,
                descending: false,
            }
        }
    }
}

/// Natural name order: sort key bytes, then the raw UTF-16 name, then the entry index.
#[inline]
fn cmp_name(listing: &Listing, a: u32, b: u32) -> std::cmp::Ordering {
    match (listing.get(a as usize), listing.get(b as usize)) {
        (Some(ea), Some(eb)) => listing
            .key_bytes(ea)
            .cmp(listing.key_bytes(eb))
            .then_with(|| listing.name_utf16(ea).cmp(listing.name_utf16(eb)))
            .then(a.cmp(&b)),
        _ => a.cmp(&b),
    }
}

/// Ordinal comparison of two extensions with ASCII letters lowercased (the Type sort order).
fn cmp_extension(a: &[u16], b: &[u16]) -> std::cmp::Ordering {
    let fold = |c: u16| {
        if (u16::from(b'A')..=u16::from(b'Z')).contains(&c) {
            c + 32
        } else {
            c
        }
    };
    a.iter().map(|&c| fold(c)).cmp(b.iter().map(|&c| fold(c)))
}

/// Packs the first 4 UTF-16 units of the extension (ASCII lowercased) into a big-endian `u64`, so
/// comparing the integers compares extensions ordinally. Names without a dot have extension "".
/// Longer extensions tie on their first 4 units; `View::derive` breaks those ties with
/// `cmp_extension`.
pub fn packed_extension(name: &[u16]) -> u64 {
    let Some(dot) = name.iter().rposition(|&c| c == u16::from(b'.')) else {
        return 0;
    };
    let mut packed = 0u64;
    for i in 0..4 {
        let c = name.get(dot + 1 + i).copied().unwrap_or(0);
        let c = if (u16::from(b'A')..=u16::from(b'Z')).contains(&c) {
            c + 32
        } else {
            c
        };
        packed = (packed << 16) | u64::from(c);
    }
    packed
}

/// Returns the extension (after the last dot) of `name`, or empty.
pub fn extension(name: &[u16]) -> &[u16] {
    match name.iter().rposition(|&c| c == u16::from(b'.')) {
        Some(dot) => &name[dot + 1..],
        None => &[],
    }
}

/// Builds an in-memory listing shaped like `cargo xtask fixtures` output (mixed Korean/English
/// names, varied sizes and dates, 1 folder in 50) for perf checks.
pub fn fixture_listing(count: usize) -> Listing {
    let mut l = Listing::with_capacity(count, count * 20);
    for i in 0..count {
        let name: Vec<u16> = fixture_name(i).encode_utf16().collect();
        let attrs = if i % 50 == 0 {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            0x20
        };
        let size = (i as u64).wrapping_mul(7919) % 900_000;
        let mtime = 133_000_000_000_000_000 + (i as i64).wrapping_mul(104_729) % 10_000_000_000;
        l.push(&name, size, mtime, attrs);
    }
    l
}

/// File name of fixture entry `i` (shared by `xtask fixtures` and `fixture_listing`).
pub fn fixture_name(i: usize) -> String {
    match i % 3 {
        0 => format!("보고서_{i:05}_최종.xlsx"),
        1 => format!("photo_{i:05}.jpg"),
        _ => format!("Notes {} draft{}.txt", i % 997, i),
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
        let dir: Vec<u16> = "C:/verified".encode_utf16().collect();
        listing.local_dir = Some(dir.clone());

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
        assert_eq!(
            listing.local_dir.as_ref(),
            Some(&dir),
            "kept by the compaction"
        );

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
        assert_eq!(
            listing.local_dir.as_ref(),
            Some(&dir),
            "kept by the rename compaction"
        );
    }

    fn u16s(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn names_in_order(listing: &Listing, view: &View) -> Vec<String> {
        (0..view.len())
            .map(|r| {
                let e = listing.get(view.entry_index(r).unwrap()).unwrap();
                String::from_utf16_lossy(listing.name_utf16(e))
            })
            .collect()
    }

    #[test]
    fn natural_sort_folders_first_every_column_both_directions() {
        let mut l = Listing::new();
        // (name, size, mtime, attrs)
        for (n, size, mtime, attrs) in [
            ("file10.txt", 5, 300, 0x20),
            ("file2.txt", 50, 100, 0x20),
            ("File1.TXT", 50, 200, 0x20),
            ("zeta", 0, 50, 0x10),
            ("alpha", 0, 400, 0x10),
            ("보고서 2.xlsx", 7, 250, 0x20),
            ("readme", 1, 10, 0x20),
        ] {
            l.push(&u16s(n), size, mtime, attrs);
        }
        let by = |column, descending| {
            names_in_order(&l, &View::sorted(&l, SortSpec { column, descending }))
        };

        assert_eq!(
            by(SortColumn::Name, false)[..5],
            ["alpha", "zeta", "File1.TXT", "file2.txt", "file10.txt"]
        );
        let name_desc = by(SortColumn::Name, true);
        assert_eq!(name_desc[..2], ["zeta", "alpha"], "folders stay first");
        assert_eq!(
            name_desc[name_desc.len() - 3..],
            ["file10.txt", "file2.txt", "File1.TXT"]
        );

        // Size: folders by name first, equal sizes (50) tie-break by natural name order.
        assert_eq!(
            by(SortColumn::Size, false),
            [
                "alpha",
                "zeta",
                "readme",
                "file10.txt",
                "보고서 2.xlsx",
                "File1.TXT",
                "file2.txt"
            ]
        );
        assert_eq!(
            by(SortColumn::Size, true),
            [
                "alpha",
                "zeta",
                "File1.TXT",
                "file2.txt",
                "보고서 2.xlsx",
                "file10.txt",
                "readme"
            ]
        );
        assert_eq!(
            by(SortColumn::Modified, false),
            [
                "zeta",
                "alpha",
                "readme",
                "file2.txt",
                "File1.TXT",
                "보고서 2.xlsx",
                "file10.txt"
            ]
        );
        assert_eq!(by(SortColumn::Modified, true)[..2], ["alpha", "zeta"]);
        // Type: "" < "txt" (case-insensitive) < "xlsx"; ties by name.
        assert_eq!(
            by(SortColumn::Type, false),
            [
                "alpha",
                "zeta",
                "readme",
                "File1.TXT",
                "file2.txt",
                "file10.txt",
                "보고서 2.xlsx"
            ]
        );
        assert_eq!(
            by(SortColumn::Type, true),
            [
                "alpha",
                "zeta",
                "보고서 2.xlsx",
                "File1.TXT",
                "file2.txt",
                "file10.txt",
                "readme"
            ]
        );
    }

    /// Type order compares the whole extension: `json` < `jsonl` < `jsonx`, even though the
    /// packed key holds only 4 units; both directions, and with the tie split across batches.
    #[test]
    fn type_sort_compares_the_whole_extension() {
        let names = [
            "a.jsonl",
            "z.json",
            "m.JSONX",
            "b.jsonl",
            "c.txt",
            "d.jso",
            "dir.jsonl",
        ];
        let mut full = Listing::new();
        for n in names {
            full.push(
                &u16s(n),
                0,
                0,
                if n.starts_with("dir") { 0x10 } else { 0x20 },
            );
        }
        let spec = |descending| SortSpec {
            column: SortColumn::Type,
            descending,
        };
        assert_eq!(
            names_in_order(&full, &View::sorted(&full, spec(false))),
            [
                "dir.jsonl",
                "d.jso",
                "z.json",
                "a.jsonl",
                "b.jsonl",
                "m.JSONX",
                "c.txt"
            ]
        );
        assert_eq!(
            names_in_order(&full, &View::sorted(&full, spec(true))),
            [
                "dir.jsonl",
                "c.txt",
                "m.JSONX",
                "a.jsonl",
                "b.jsonl",
                "z.json",
                "d.jso"
            ]
        );

        for descending in [false, true] {
            let mut streamed = Listing::new();
            let mut view = View::sorted(&streamed, spec(descending));
            for batch in [&names[..2], &names[2..4], &names[4..]] {
                let mut chunk = Listing::new();
                for n in batch {
                    chunk.push(
                        &u16s(n),
                        0,
                        0,
                        if n.starts_with("dir") { 0x10 } else { 0x20 },
                    );
                }
                let old = streamed.len();
                streamed.extend_from_chunk(&chunk);
                view.append(&streamed, old);
            }
            assert_eq!(
                names_in_order(&streamed, &view),
                names_in_order(&full, &View::sorted(&full, spec(descending)))
            );
        }
    }

    #[test]
    fn appended_batches_merge_into_the_same_order_as_a_full_sort() {
        let mut full = Listing::new();
        let mut streamed = Listing::new();
        let spec = SortSpec {
            column: SortColumn::Size,
            descending: true,
        };
        let mut view = View::sorted(&streamed, spec);
        for batch in 0..5u64 {
            let mut chunk = Listing::new();
            for i in 0..200u64 {
                let n = (i * 7919 + batch * 31) % 1000;
                let name = u16s(&format!("item {n} b{batch}.dat"));
                full.push(&name, n % 13, 0, if n % 17 == 0 { 0x10 } else { 0x20 });
                chunk.push(&name, n % 13, 0, if n % 17 == 0 { 0x10 } else { 0x20 });
            }
            let old = streamed.len();
            streamed.extend_from_chunk(&chunk);
            view.append(&streamed, old);
        }
        assert_eq!(
            names_in_order(&streamed, &view),
            names_in_order(&full, &View::sorted(&full, spec))
        );
    }

    #[test]
    fn spec_click_toggles_direction_only_on_same_column() {
        let s = SortSpec::default();
        assert!(s.clicked(SortColumn::Name).descending);
        let t = s.clicked(SortColumn::Size);
        assert_eq!((t.column, t.descending), (SortColumn::Size, false));
    }

    /// §2.3: key order vs `StrCmpLogicalW` on a broad corpus. Known differences are listed and
    /// documented in docs/architecture.md §2.3; any other difference fails the test.
    #[test]
    fn sort_key_order_matches_strcmplogicalw_except_documented_cases() {
        let corpus = [
            "file2.txt",
            "file10.txt",
            "file1.txt",
            "File3.txt",
            "file02.txt",
            "file002.txt",
            "a",
            "A",
            "b",
            "B",
            "_a",
            "-a",
            ".a",
            "~a",
            "!a",
            "#a",
            "(a)",
            "[a]",
            "a b",
            "a  b",
            "a-b",
            "a_b",
            "a.b",
            "ab",
            "a1",
            "a01",
            "a001",
            "a1b",
            "a01b",
            "a10b",
            "a9b",
            "x99999999999999999999",
            "x100000000000000000000",
            "x0",
            "x00",
            "1",
            "01",
            "10",
            "1.5",
            "1.10",
            "v1.2.10",
            "v1.2.9",
            "보고서",
            "보고서 2",
            "보고서 10",
            "보고서2",
            "가",
            "나",
            "다",
            "ㄱ",
            "한글a",
            "한글A",
            "한글1",
            "日本",
            "Ωmega",
            "émile",
            "emile",
            "Zeta",
            "zeta",
            "Äpfel",
            "apfel",
            "photo_00001.jpg",
            "photo_00010.jpg",
            "보고서_00003_최종.xlsx",
            "보고서_00030_최종.xlsx",
            "😀smile",
            "smile",
        ];
        let names: Vec<Vec<u16>> = corpus.iter().map(|s| u16s(s)).collect();
        let mut l = Listing::new();
        for n in &names {
            l.push(n, 0, 0, 0x20);
        }
        let key_order = names_in_order(&l, &View::sorted(&l, SortSpec::default()));
        let mut logical: Vec<&str> = corpus.to_vec();
        logical.sort_by(|a, b| {
            let wa = qx_win::WideCString::new(a).unwrap();
            let wb = qx_win::WideCString::new(b).unwrap();
            qx_win::text::compare_logical(&wa, &wb).then_with(|| a.cmp(b))
        });
        let pos = |order: &[String], s: &str| order.iter().position(|x| x == s).unwrap();
        let logical_owned: Vec<String> = logical.iter().map(|s| s.to_string()).collect();
        let mut diffs = Vec::new();
        for (i, a) in corpus.iter().enumerate() {
            for b in &corpus[i + 1..] {
                let k = pos(&key_order, a) < pos(&key_order, b);
                let g = pos(&logical_owned, a) < pos(&logical_owned, b);
                if k != g {
                    diffs.push(format!("{a} / {b}"));
                }
            }
        }
        let documented: &[&str] = &DOCUMENTED_ORDER_DIFFERENCES;
        let unexpected: Vec<&String> = diffs
            .iter()
            .filter(|d| !documented.contains(&d.as_str()))
            .collect();
        assert!(
            unexpected.is_empty(),
            "undocumented order differences vs StrCmpLogicalW: {unexpected:?}\nall: {diffs:?}"
        );
    }

    /// Pairs whose relative order differs between the sort keys and `StrCmpLogicalW`.
    const DOCUMENTED_ORDER_DIFFERENCES: [&str; 0] = [];

    /// Budget B4 (§5): re-sort 100,000 entries by name <= 15 ms, by size/date/type <= 5 ms.
    /// `cargo test -p qx-core --release -- --ignored perf`.
    #[test]
    #[ignore = "perf budget, run in release"]
    fn perf_resort_100k_within_b4() {
        // `xtask perf --ci` sets 3: CI runners get 3x the time targets (§5).
        let scale: f64 = std::env::var("QX_PERF_TIME_SCALE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1.0);
        let l = crate::listing::fixture_listing(100_000);
        let t = std::time::Instant::now();
        let mut view = View::sorted(&l, SortSpec::default());
        println!(
            "full name sort of 100k (keys exist, part of B3): {:.2} ms",
            t.elapsed().as_secs_f64() * 1000.0
        );
        for (column, budget_ms) in [
            (SortColumn::Name, 15.0 * scale),
            (SortColumn::Size, 5.0 * scale),
            (SortColumn::Modified, 5.0 * scale),
            (SortColumn::Type, 5.0 * scale),
        ] {
            // One discarded warm-up run, then the median of 21 (7 let one short stall decide it).
            const RUNS: usize = 21;
            let mut runs = Vec::with_capacity(RUNS);
            for i in 0..=RUNS {
                // Start from another column so each run is a real re-sort.
                view.set_sort(
                    &l,
                    SortSpec {
                        column: SortColumn::Size,
                        descending: true,
                    },
                );
                let spec = SortSpec {
                    column,
                    descending: i % 2 == 1,
                };
                let t = std::time::Instant::now();
                view.set_sort(&l, spec);
                if i > 0 {
                    runs.push(t.elapsed().as_secs_f64() * 1000.0);
                }
            }
            runs.sort_by(f64::total_cmp);
            let median = runs[RUNS / 2];
            println!(
                "B4 {column:?}: median {median:.2} ms, min {:.2} ms (n={RUNS})",
                runs[0]
            );
            assert!(
                median <= budget_ms,
                "B4 {column:?} {median:.2} ms > {budget_ms} ms"
            );
        }
    }
}

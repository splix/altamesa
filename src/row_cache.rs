/// Read-ahead chunk: when loading, read at least this many rows
/// so the cache stays warm for nearby scrolling.
pub const READ_AHEAD_ROWS: usize = 10_000;

/// Sliding window of decoded display rows.
///
/// Every data source decodes rows from a different storage layout, but they
/// all serve the viewport from one contiguous run of stringified rows.
/// Keeping the window bookkeeping in one place leaves the sources with only
/// the format-specific decoding.
pub struct RowCache {
    /// Global row index of the first cached row.
    start: usize,
    rows: Vec<Vec<String>>,
}

impl RowCache {
    pub fn new() -> Self {
        Self {
            start: 0,
            rows: Vec::new(),
        }
    }

    /// Global row index of the first cached row.
    pub fn start(&self) -> usize {
        self.start
    }

    /// Global row index one past the last cached row.
    pub fn end(&self) -> usize {
        self.start + self.rows.len()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Row by global index; None when outside the cached window.
    pub fn get(&self, index: usize) -> Option<&Vec<String>> {
        self.rows.get(index.checked_sub(self.start)?)
    }

    /// The cached rows, in window order. Used for content sampling.
    pub fn rows(&self) -> &[Vec<String>] {
        &self.rows
    }

    /// Whether the whole range `[from..up_to)` is cached.
    pub fn covers(&self, from: usize, up_to: usize) -> bool {
        from >= self.start && up_to <= self.end()
    }

    /// Discard everything and start a new window at `start`.
    pub fn replace(&mut self, start: usize, rows: Vec<Vec<String>>) {
        self.start = start;
        self.rows = rows;
    }

    /// Add one row at the end of the window.
    pub fn push(&mut self, row: Vec<String>) {
        self.rows.push(row);
    }

    /// Add rows at the end of the window.
    pub fn append(&mut self, mut rows: Vec<Vec<String>>) {
        self.rows.append(&mut rows);
    }

    /// Add rows immediately before the current window, moving the start
    /// back to `start`. The caller must supply exactly the gap rows.
    pub fn prepend(&mut self, start: usize, mut rows: Vec<Vec<String>>) {
        debug_assert_eq!(start + rows.len(), self.start);
        rows.append(&mut self.rows);
        self.rows = rows;
        self.start = start;
    }

    /// Drop rows before `keep_from`.
    pub fn evict_before(&mut self, keep_from: usize) {
        let evict = keep_from.saturating_sub(self.start).min(self.rows.len());
        if evict > 0 {
            self.rows.drain(..evict);
            self.start += evict;
        }
    }

    /// Drop rows at and after global index `end`.
    pub fn truncate_end(&mut self, end: usize) {
        self.rows.truncate(end.saturating_sub(self.start));
    }

    /// Shrink to at most `max_rows`, but never evict `keep_from` or later
    /// rows — only the caller knows which rows the user is viewing.
    pub fn evict_to_limit(&mut self, max_rows: usize, keep_from: usize) {
        if self.rows.len() <= max_rows {
            return;
        }
        let safe_to_evict = keep_from.saturating_sub(self.start);
        let need_to_evict = self.rows.len() - max_rows;
        let evict = safe_to_evict.min(need_to_evict);
        if evict > 0 {
            self.rows.drain(..evict);
            self.start += evict;
            tracing::debug!(evict, cache_start = self.start, "evicted rows");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(n: usize) -> Vec<String> {
        vec![n.to_string()]
    }

    fn rows(range: std::ops::Range<usize>) -> Vec<Vec<String>> {
        range.map(row).collect()
    }

    #[test]
    fn test_get_by_global_index() {
        let mut cache = RowCache::new();
        cache.replace(10, rows(10..20));

        assert!(cache.get(9).is_none());
        assert_eq!(cache.get(10), Some(&row(10)));
        assert_eq!(cache.get(19), Some(&row(19)));
        assert!(cache.get(20).is_none());
    }

    #[test]
    fn test_covers() {
        let mut cache = RowCache::new();
        cache.replace(10, rows(10..20));

        assert!(cache.covers(10, 20));
        assert!(cache.covers(12, 15));
        assert!(!cache.covers(9, 15));
        assert!(!cache.covers(15, 21));
    }

    #[test]
    fn test_append_and_evict_before() {
        let mut cache = RowCache::new();
        cache.replace(0, rows(0..10));
        cache.append(rows(10..20));

        assert_eq!(cache.end(), 20);

        cache.evict_before(5);
        assert_eq!(cache.start(), 5);
        assert!(cache.get(4).is_none());
        assert_eq!(cache.get(5), Some(&row(5)));
    }

    #[test]
    fn test_prepend() {
        let mut cache = RowCache::new();
        cache.replace(10, rows(10..20));
        cache.prepend(5, rows(5..10));

        assert_eq!(cache.start(), 5);
        assert_eq!(cache.get(5), Some(&row(5)));
        assert_eq!(cache.get(19), Some(&row(19)));
    }

    #[test]
    fn test_truncate_end() {
        let mut cache = RowCache::new();
        cache.replace(10, rows(10..30));
        cache.truncate_end(20);

        assert_eq!(cache.end(), 20);
        assert_eq!(cache.get(19), Some(&row(19)));
        assert!(cache.get(20).is_none());
    }

    #[test]
    fn test_evict_to_limit_keeps_viewed_rows() {
        let mut cache = RowCache::new();
        cache.replace(0, rows(0..100));

        // Viewing row 20: only rows before it may go
        cache.evict_to_limit(50, 20);

        assert_eq!(cache.start(), 20);
        assert_eq!(cache.len(), 80);

        // Nothing safe to evict when viewing the start
        cache.evict_to_limit(50, 20);
        assert_eq!(cache.len(), 80);
    }
}

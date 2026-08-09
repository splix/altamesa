use crate::cell::Row;
use std::fmt;
use std::sync::{Arc, Mutex};

/// Most of one value a detail view will hold.
///
/// A cell can be larger than the machine's memory. Showing the first gigabyte
/// and saying so beats refusing to open it, and beats being killed trying.
pub const MAX_CELL_BYTES: usize = 1024 * 1024 * 1024;

/// How much of a cell's content the caller has a use for.
///
/// A view and a file want different things from the same value, and the
/// difference has to reach the reader: it is what decides whether gigabytes
/// past the display cap are worth materialising at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellExtent {
    /// At most [`MAX_CELL_BYTES`] — as much as a view can show, and a bound
    /// that keeps a runaway value from taking the app down with it.
    Viewable,
    /// The value whole, however large: a file saved from a cell is expected
    /// to be the cell, not a prefix of it.
    Whole,
}

impl CellExtent {
    fn limit(self) -> usize {
        match self {
            Self::Viewable => MAX_CELL_BYTES,
            Self::Whole => usize::MAX,
        }
    }
}

/// Content read from a binary cell.
///
/// Handed around behind an [`std::sync::Arc`]: it travels through the message
/// queue, which clones freely, and this is the one payload in the app that
/// can be a gigabyte.
pub struct CellContent {
    /// The bytes, never more than the [`CellExtent`] they were read at.
    pub bytes: Vec<u8>,
    /// What the file holds, which may be more than `bytes` does.
    pub total_len: usize,
}

impl CellContent {
    /// Copy out of a value already in memory, so a value larger than the
    /// extent costs only what is kept.
    pub fn from_slice(bytes: &[u8], extent: CellExtent) -> Self {
        Self {
            bytes: bytes[..bytes.len().min(extent.limit())].to_vec(),
            total_len: bytes.len(),
        }
    }

    /// Take ownership of a value, dropping anything past the extent.
    pub fn from_vec(mut bytes: Vec<u8>, extent: CellExtent) -> Self {
        let total_len = bytes.len();
        if total_len > extent.limit() {
            bytes.truncate(extent.limit());
            // The tail is gone; hand its memory back rather than holding a
            // gigabyte-shaped allocation for the life of the window
            bytes.shrink_to_fit();
        }
        Self { bytes, total_len }
    }

    pub fn is_truncated(&self) -> bool {
        self.total_len > self.bytes.len()
    }
}

impl fmt::Debug for CellContent {
    /// Sizes, never content: a derived Debug would print a gigabyte of bytes
    /// the first time anything logs a message carrying one.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CellContent")
            .field("bytes", &self.bytes.len())
            .field("total_len", &self.total_len)
            .finish()
    }
}

/// Reads one binary cell's content, on its own.
///
/// Detached from the data source on purpose: a blob read takes as long as it
/// takes, and the table renders through a try-lock on that source — a read
/// holding the lock would blank every visible row until it finished. Building
/// the reader needs the source (it resolves where the value lives); running it
/// does not.
pub trait CellReader: Send {
    fn read(self: Box<Self>, extent: CellExtent) -> Option<CellContent>;
}

/// Trait for data sources that provide tabular data.
/// Handles loading, caching, and accessing row data.
pub trait DataSource {
    /// Column headers
    fn headers(&self) -> &[String];

    /// Get a single row by index, returns None if index is out of bounds
    /// or if the row is not currently cached.
    fn get_row(&self, index: usize) -> Option<&Row>;

    /// Number of rows currently known to exist.
    /// May increase as more data is discovered. Final when [`is_eof`] returns true.
    fn known_row_count(&self) -> usize;

    /// Whether we've reached the end of the data
    fn is_eof(&self) -> bool;

    /// Ensure rows in the range `[from..up_to)` are loaded and accessible via [`get_row`].
    /// Returns true if new rows were loaded.
    fn ensure_rows_loaded(&mut self, from: usize, up_to: usize) -> bool;

    /// A reader for a binary cell's full content.
    ///
    /// Rows keep large binary values as a size hint only — holding megabyte
    /// blobs for thousands of cached rows would cost more memory than the
    /// table itself — so a view that needs the actual bytes asks for a reader
    /// and runs it off the UI's path. Returns None when the cell is not
    /// binary, or when the source cannot reach it.
    ///
    /// The default suits formats without a binary type, such as CSV.
    fn cell_reader(&self, _row: usize, _column: usize) -> Option<Box<dyn CellReader>> {
        None
    }
}

/// A data source as consumed by the UI.
/// `Send` because loading runs on a worker thread while the UI renders.
pub trait TableData: DataSource + Send {}

impl<T: DataSource + Send> TableData for T {}

/// The open source, as the UI and its workers share it.
pub type SharedSource = Arc<Mutex<Box<dyn TableData>>>;

/// Read one cell's content from a shared source.
///
/// Holds the lock only long enough to find out where the value lives — the
/// read itself runs without it, so the table keeps rendering and keeps
/// loading rows while a gigabyte comes off disk.
///
/// Blocks: belongs on a worker thread, never on the UI's.
pub fn read_cell(
    data: &SharedSource,
    row: usize,
    column: usize,
    extent: CellExtent,
) -> Option<CellContent> {
    let reader = data
        .lock()
        .expect("data source lock poisoned")
        .cell_reader(row, column);
    reader?.read(extent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_content_within_the_cap_is_kept_whole() {
        let content = CellContent::from_vec(vec![1u8, 2, 3], CellExtent::Viewable);
        assert_eq!(content.bytes, vec![1, 2, 3]);
        assert_eq!(content.total_len, 3);
        assert!(!content.is_truncated());
    }

    #[test]
    fn test_content_past_the_cap_remembers_its_real_size() {
        // Not run at MAX_CELL_BYTES: allocating a gigabyte to prove a
        // comparison would make the suite unusable
        let mut content = CellContent::from_vec(vec![0u8; 10], CellExtent::Viewable);
        content.bytes.truncate(4);
        assert!(content.is_truncated());
        assert_eq!(content.total_len, 10);
    }

    #[test]
    fn test_a_whole_read_has_no_cap() {
        assert_eq!(CellExtent::Whole.limit(), usize::MAX);
        assert_eq!(CellExtent::Viewable.limit(), MAX_CELL_BYTES);
    }
}

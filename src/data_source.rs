use crate::cell::Row;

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
}

/// A data source as consumed by the UI.
/// `Send` because loading runs on a worker thread while the UI renders.
pub trait TableData: DataSource + Send {}

impl<T: DataSource + Send> TableData for T {}

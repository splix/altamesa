/// Trait for data sources that provide tabular data.
/// Handles loading, caching, and accessing row data.
pub trait DataSource {
    /// Column headers
    fn headers(&self) -> &[String];

    /// Get a single row by index, returns None if index is out of bounds
    /// or if the row is not currently cached.
    fn get_row(&self, index: usize) -> Option<&Vec<String>>;

    /// Number of rows currently known to exist.
    /// May increase as more data is discovered. Final when [`is_eof`] returns true.
    fn known_row_count(&self) -> usize;

    /// Whether we've reached the end of the data
    fn is_eof(&self) -> bool;

    /// Ensure rows in the range `[from..up_to)` are loaded and accessible via [`get_row`].
    /// Returns true if new rows were loaded.
    fn ensure_rows_loaded(&mut self, from: usize, up_to: usize) -> bool;
}

/// Shared placeholder for binary cells. Blobs render as their size so the
/// same data looks identical in every format, and because dumping
/// multi-megabyte values into the UI is unreadable and expensive.
pub fn bytes_placeholder(len: usize) -> String {
    format!("<{} bytes>", len)
}

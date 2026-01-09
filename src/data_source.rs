/// Trait for data sources that can provide tabular data for display.
/// Implementations handle loading, caching, and accessing row data.
pub trait DataSource {
    /// Column headers
    fn headers(&self) -> &[String];

    /// Estimated column widths in pixels
    fn column_widths(&self) -> &[f32];

    /// Get a single row by index, returns None if index is out of bounds
    fn get_row(&self, index: usize) -> Option<&Vec<String>>;

    /// Number of rows currently loaded/known
    fn known_row_count(&self) -> usize;

    /// Whether we've reached the end of the data
    fn is_eof(&self) -> bool;

    /// Ensure rows are loaded up to the given index.
    /// Returns true if new rows were loaded.
    fn ensure_rows_loaded(&mut self, up_to: usize) -> bool;
}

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

/// Byte arrays up to this length render as hex, so standard fixed-size
/// values — hashes (SHA-256 is 32 bytes), UUIDs, addresses — stay readable.
const MAX_HEX_BYTES: usize = 32;

/// Shared display form for binary cell values, so the same data looks
/// identical in every file format: short values as hex, anything longer as
/// a size placeholder — dumping large blobs into the UI is unreadable and
/// expensive. The size hint reads only the slice length, so callers may
/// pass a slice into a huge buffer without paying for its content.
pub fn format_bytes(bytes: &[u8]) -> String {
    if bytes.len() > MAX_HEX_BYTES {
        return format!("<{} bytes>", bytes.len());
    }
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(hex, "{:02x}", byte).expect("writing to a String cannot fail");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_short_bytes_as_hex() {
        assert_eq!(format_bytes(&[0x01, 0xab, 0xff]), "01abff");
    }

    #[test]
    fn test_empty_bytes() {
        assert_eq!(format_bytes(&[]), "");
    }

    #[test]
    fn test_sha256_sized_bytes_as_hex() {
        let digest = [0x5au8; 32];
        assert_eq!(format_bytes(&digest), "5a".repeat(32));
    }

    #[test]
    fn test_long_bytes_as_size_hint() {
        let blob = [0u8; 33];
        assert_eq!(format_bytes(&blob), "<33 bytes>");
    }
}

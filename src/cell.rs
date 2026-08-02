use std::fmt;

/// Byte arrays up to this length render as hex, so standard fixed-size
/// values — hashes (SHA-256 is 32 bytes), UUIDs, addresses — stay readable.
const MAX_HEX_BYTES: usize = 32;

/// A row as served to the viewport.
pub type Row = Vec<CellValue>;

/// A single table cell, kept as a typed projection of the source value
/// rather than pre-rendered text, so views can format values (alignment,
/// number formats, hex/size toggles) without re-reading the file.
///
/// This is not the source's type system: each file format maps its richer
/// types onto these few shapes, and values without a dedicated shape yet
/// (timestamps, decimals, nested records) arrive as [`CellValue::Text`].
/// New shapes are meant to be added as display features need them.
#[derive(Debug, Clone, PartialEq)]
pub enum CellValue {
    /// The source has no value here (null, or a missing field). Distinct
    /// from empty text or zero-length bytes, which are values.
    Empty,
    /// The value exists but has not arrived yet, so views render a
    /// skeleton placeholder instead of pretending the cell is empty.
    /// Kept per cell, not per row: sources that store columns in separate
    /// locations can deliver a row before all of its cells.
    Pending,
    Text(String),
    Number(Number),
    Bytes(CellBytes),
}

/// Numeric cell payload.
///
/// The machine type a value was read as is preserved, because widening
/// changes the rendered text: `0.1f32` printed through f64 becomes
/// `0.10000000149011612`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Number {
    Int(i64),
    /// Unsigned kept apart from [`Number::Int`]: the upper half of the u64
    /// range does not fit i64.
    UInt(u64),
    Float32(f32),
    Float64(f64),
}

/// Binary cell payload: the content itself, or only its size when the
/// content is not worth carrying.
#[derive(Debug, Clone, PartialEq)]
pub enum CellBytes {
    Inline(Vec<u8>),
    /// Only the length is retained: a large blob would bloat the row cache
    /// while rendering as a size hint anyway.
    Size(usize),
}

impl CellBytes {
    pub fn len(&self) -> usize {
        match self {
            Self::Inline(bytes) => bytes.len(),
            Self::Size(size) => *size,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl From<&[u8]> for CellBytes {
    /// Values beyond the hex display limit keep only their size. Reading a
    /// slice length costs nothing, so callers may pass a slice into a huge
    /// buffer without paying for its content.
    fn from(bytes: &[u8]) -> Self {
        if bytes.len() > MAX_HEX_BYTES {
            Self::Size(bytes.len())
        } else {
            Self::Inline(bytes.to_vec())
        }
    }
}

impl CellValue {
    /// The value as clipboard text, or None when there is nothing real to
    /// copy: no value at all, a value that has not loaded yet, or binary
    /// whose content was not retained (copying its size hint would put a
    /// made-up string on the clipboard).
    pub fn clipboard_text(&self) -> Option<String> {
        match self {
            Self::Empty | Self::Pending => None,
            Self::Bytes(CellBytes::Size(_)) => None,
            other => Some(other.to_string()),
        }
    }
}

impl fmt::Display for CellValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty | Self::Pending => Ok(()),
            Self::Text(text) => f.write_str(text),
            Self::Number(number) => number.fmt(f),
            Self::Bytes(bytes) => bytes.fmt(f),
        }
    }
}

impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int(value) => write!(f, "{}", value),
            Self::UInt(value) => write!(f, "{}", value),
            Self::Float32(value) => write!(f, "{}", value),
            Self::Float64(value) => write!(f, "{}", value),
        }
    }
}

impl fmt::Display for CellBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // The same rule for every file format: short values as hex,
            // anything longer as a size placeholder — dumping large blobs
            // into the UI is unreadable and expensive
            Self::Inline(bytes) if bytes.len() <= MAX_HEX_BYTES => {
                for byte in bytes {
                    write!(f, "{:02x}", byte)?;
                }
                Ok(())
            }
            _ => write!(f, "<{} bytes>", self.len()),
        }
    }
}

impl From<&str> for CellValue {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<String> for CellValue {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<i64> for CellValue {
    fn from(value: i64) -> Self {
        Self::Number(Number::Int(value))
    }
}

impl From<u64> for CellValue {
    fn from(value: u64) -> Self {
        Self::Number(Number::UInt(value))
    }
}

impl From<f32> for CellValue {
    fn from(value: f32) -> Self {
        Self::Number(Number::Float32(value))
    }
}

impl From<f64> for CellValue {
    fn from(value: f64) -> Self {
        Self::Number(Number::Float64(value))
    }
}

impl From<&[u8]> for CellValue {
    fn from(value: &[u8]) -> Self {
        Self::Bytes(CellBytes::from(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_short_bytes_as_hex() {
        assert_eq!(CellValue::from(&[0x01u8, 0xab, 0xff][..]).to_string(), "01abff");
    }

    #[test]
    fn test_empty_bytes_are_bytes_not_empty() {
        let cell = CellValue::from(&[][..]);
        assert_eq!(cell, CellValue::Bytes(CellBytes::Inline(Vec::new())));
        assert_eq!(cell.to_string(), "");
    }

    #[test]
    fn test_sha256_sized_bytes_as_hex() {
        let digest = [0x5au8; 32];
        assert_eq!(CellValue::from(&digest[..]).to_string(), "5a".repeat(32));
    }

    #[test]
    fn test_long_bytes_keep_only_size() {
        let blob = [0u8; 33];
        let cell = CellValue::from(&blob[..]);
        assert_eq!(cell, CellValue::Bytes(CellBytes::Size(33)));
        assert_eq!(cell.to_string(), "<33 bytes>");
    }

    #[test]
    fn test_empty_displays_as_nothing() {
        assert_eq!(CellValue::Empty.to_string(), "");
    }

    #[test]
    fn test_pending_displays_as_nothing() {
        assert_eq!(CellValue::Pending.to_string(), "");
    }

    #[test]
    fn test_clipboard_text_for_values() {
        assert_eq!(
            CellValue::from("hello").clipboard_text(),
            Some("hello".to_string())
        );
        assert_eq!(CellValue::from(42i64).clipboard_text(), Some("42".to_string()));
        assert_eq!(
            CellValue::from(&[0x01u8, 0xab][..]).clipboard_text(),
            Some("01ab".to_string())
        );
    }

    #[test]
    fn test_no_clipboard_text_without_content() {
        assert_eq!(CellValue::Empty.clipboard_text(), None);
        assert_eq!(CellValue::Pending.clipboard_text(), None);
        // Size-only binary: the content is gone, only the length is known
        assert_eq!(
            CellValue::Bytes(CellBytes::Size(4096)).clipboard_text(),
            None
        );
    }

    #[test]
    fn test_float32_displays_at_its_own_precision() {
        // Through f64 this would print as 0.10000000149011612
        assert_eq!(CellValue::from(0.1f32).to_string(), "0.1");
        assert_eq!(CellValue::from(0.1f64).to_string(), "0.1");
    }

    #[test]
    fn test_int_display() {
        assert_eq!(CellValue::from(9999999999i64).to_string(), "9999999999");
    }
}

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

/// Byte arrays up to this length render as hex, so standard fixed-size
/// values — hashes (SHA-256 is 32 bytes), UUIDs, addresses — stay readable.
const MAX_HEX_BYTES: usize = 32;

/// Digits of size a binary column is measured for, however small the sizes
/// in the sampled rows happen to be.
///
/// Sizes vary row to row far more than text does, so a column fitted to the
/// `<1243 bytes>` at the top of the file clips the `<106195 bytes>` a few
/// screens down. Seven digits covers blobs up to ~10 MB; past that the
/// column has to be widened by hand.
const SIZE_HINT_DIGITS: u32 = 7;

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
    /// Shared, not owned: a row is cloned to reach the view on every frame,
    /// and a text cell can hold a megabyte the table shows sixty characters
    /// of. Copying that per frame is what makes a table stop scrolling.
    Text(Arc<str>),
    Number(Number),
    Bytes(CellBytes),
}

/// Numeric cell payload.
///
/// The type a value was read as is preserved, because widening changes what
/// the value looks like: `0.1f32` printed through f64 becomes
/// `0.10000000149011612`, and a four-byte INT32 must not appear as eight
/// bytes in a byte view.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Number {
    /// Signed integer, carried in an i64 whatever width the source declared.
    Int { value: i64, width: IntWidth },
    /// Unsigned kept apart from [`Number::Int`]: the upper half of the u64
    /// range does not fit i64.
    UInt { value: u64, width: IntWidth },
    Float32(f32),
    Float64(f64),
}

/// The width the source declares an integer at.
///
/// Kept because a byte view has to show the value as its own type: a Parquet
/// INT32 is four bytes even though every integer column arrives here widened
/// to i64.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntWidth {
    Bits8,
    Bits16,
    Bits32,
    Bits64,
}

impl IntWidth {
    pub fn bytes(self) -> usize {
        match self {
            Self::Bits8 => 1,
            Self::Bits16 => 2,
            Self::Bits32 => 4,
            Self::Bits64 => 8,
        }
    }
}

impl Number {
    /// The value at the width the source declared it, most significant byte
    /// first — the order the number reads in, so its bytes line up with the
    /// digits shown next to them.
    ///
    /// This is the value, not the file: Parquet stores its fixed-width
    /// integers the other way round and Avro varint-encodes them, and
    /// neither of those encodings is what this view is about.
    fn to_be_bytes(self) -> Vec<u8> {
        // The value arrives widened to 64 bits; its own width is the tail of
        // that, big end first
        fn narrow(bytes: [u8; 8], width: IntWidth) -> Vec<u8> {
            bytes[bytes.len() - width.bytes()..].to_vec()
        }
        match self {
            Self::Int { value, width } => narrow(value.to_be_bytes(), width),
            Self::UInt { value, width } => narrow(value.to_be_bytes(), width),
            Self::Float32(value) => value.to_be_bytes().to_vec(),
            Self::Float64(value) => value.to_be_bytes().to_vec(),
        }
    }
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

    /// Whether the value renders as a size hint rather than as hex digits.
    fn shows_size(&self) -> bool {
        !matches!(self, Self::Inline(bytes) if bytes.len() <= MAX_HEX_BYTES)
    }

    /// The room this value's size hint asks for: never less than the floor
    /// every hint shares, so a column fitted on the small blobs at the top of
    /// a file still shows the bigger sizes further down.
    fn hint_width(&self) -> usize {
        self.to_string().len().max(size_hint_width())
    }
}

/// The room a size hint asks a column for, read off the widest hint a column
/// is fitted for so it stays right if the wording changes.
fn size_hint_width() -> usize {
    CellBytes::Size(10usize.pow(SIZE_HINT_DIGITS) - 1)
        .to_string()
        .len()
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
    /// Whether the cell holds content that is here, now — enough to copy it
    /// to the clipboard. False when there is no value at all, when it has not
    /// loaded yet, or when only a binary value's size is known: copying the
    /// size hint would put a string the file never had on the clipboard.
    pub fn has_content(&self) -> bool {
        !matches!(
            self,
            Self::Empty | Self::Pending | Self::Bytes(CellBytes::Size(_))
        )
    }

    /// Whether a detail window can show this cell. Binary whose content the
    /// cache dropped still qualifies — the window reads it from the file.
    pub fn is_inspectable(&self) -> bool {
        !matches!(self, Self::Empty | Self::Pending)
    }

    /// Whether the content lives only in the file, so a view that needs the
    /// bytes has to go and read them.
    pub fn needs_full_read(&self) -> bool {
        matches!(self, Self::Bytes(CellBytes::Size(_)))
    }

    /// The value as clipboard text, or None when there is nothing real to
    /// copy.
    pub fn clipboard_text(&self) -> Option<String> {
        self.has_content().then(|| self.to_string())
    }

    /// The value as a table cell renders it: one line, at most `max_chars`
    /// of it.
    ///
    /// A cell is a few hundred pixels wide and clips what does not fit, so
    /// the rest is invisible — and laying out a megabyte to hide all but
    /// sixty characters of it is the most expensive thing a frame can do.
    ///
    /// What a row makes of the rest is [`preview`]: a cell is one line tall
    /// and a value in a file is not.
    pub fn cell_text(&self, max_chars: usize) -> String {
        match self {
            Self::Text(text) => preview(text, max_chars),
            other => other.to_string(),
        }
    }

    /// How much room a column needs to show this value whole, in display
    /// columns — not bytes or chars, so multi-byte text (Cyrillic) does not
    /// inflate a column while double-width glyphs (CJK) get twice the room.
    ///
    /// Not always the width of the text the cell renders today: a size hint
    /// asks for the room a seven-digit size needs, whatever size it holds.
    pub fn display_width(&self, max_chars: usize) -> usize {
        use unicode_width::UnicodeWidthStr;
        match self {
            Self::Bytes(bytes) if bytes.shows_size() => bytes.hint_width(),
            other => other.cell_text(max_chars).width(),
        }
    }

    /// The width a column has to keep for this value even when space runs
    /// short, because cutting it makes it wrong rather than merely shorter.
    ///
    /// Most values survive a cut: the start of a name or of a hash still says
    /// which one it is. A size hint does not — `<106195 b` reads as neither a
    /// size nor a value — so it asks for all of its room, and everything else
    /// asks for none.
    pub fn min_display_width(&self) -> usize {
        match self {
            Self::Bytes(bytes) if bytes.shows_size() => bytes.hint_width(),
            _ => 0,
        }
    }

    /// The value as text, or None for binary: a blob has no text form, and
    /// the hex digits a binary cell renders are a byte view already — one
    /// the detail window shows properly.
    pub fn as_text(&self) -> Option<String> {
        match self {
            Self::Bytes(_) => None,
            other => Some(other.to_string()),
        }
    }

    /// The value as a file would hold it: its text where it has one, the
    /// bytes themselves where it does not.
    ///
    /// Not [`Self::raw_bytes`], which is the byte view a hex dump shows. A
    /// saved number has to read as the number — the way the table, the
    /// clipboard and the file it came from all render it — not as the eight
    /// machine bytes behind it.
    pub fn file_bytes(&self) -> Cow<'_, [u8]> {
        match self {
            // Text is already its file form; a save of it need not copy
            Self::Text(text) => Cow::Borrowed(text.as_bytes()),
            Self::Bytes(_) => self.raw_bytes(),
            other => Cow::Owned(other.to_string().into_bytes()),
        }
    }

    /// The value's content as bytes, for views that inspect it byte by byte.
    ///
    /// Binary yields the bytes the file holds and numbers their machine
    /// representation at their own width; anything the app carries as text
    /// yields that text's UTF-8, which is what a CSV number really is.
    pub fn raw_bytes(&self) -> Cow<'_, [u8]> {
        match self {
            Self::Bytes(CellBytes::Inline(bytes)) => Cow::Borrowed(bytes),
            // Only the size survived the cache; the content has to be read
            // from the file before there is anything to show
            Self::Bytes(CellBytes::Size(_)) => Cow::Owned(Vec::new()),
            Self::Text(text) => Cow::Borrowed(text.as_bytes()),
            Self::Number(number) => Cow::Owned(number.to_be_bytes()),
            other => Cow::Owned(other.to_string().into_bytes()),
        }
    }
}

/// The first line's worth of a value, for the one line a table cell has.
///
/// A cell is a row tall, and text in a file is not: a value with newlines in
/// it would be laid out over lines the row has no room for, and the rows below
/// it would be pushed out of place by a value three screens tall. Every run of
/// whitespace becomes one space so the words either side of a line break stay
/// apart, and control characters go entirely — a cell is no place for a NUL or
/// half an escape sequence.
///
/// A preview, in other words, and only that: the detail window shows the value
/// with its own lines, and the clipboard copies it that way too.
///
/// Reads at most `max_chars` characters of the value, which is a bound on the
/// work as much as on the result — this runs for every cell on screen, every
/// frame.
fn preview(text: &str, max_chars: usize) -> String {
    let mut preview = String::new();
    let mut break_pending = false;

    for char in text.chars().take(max_chars) {
        if char.is_whitespace() {
            // Not in front of the value, where it would only push the text
            // off the edge it is aligned to
            break_pending = !preview.is_empty();
        } else if !char.is_control() {
            if break_pending {
                preview.push(' ');
                break_pending = false;
            }
            preview.push(char);
        }
    }

    preview
}

/// A row the file promises but cannot deliver.
///
/// Undecodable records keep their place rather than being dropped: row
/// indexes are positions in the file, and a source that quietly skipped a
/// record would shift every row below it — and then read the wrong one back
/// when asked to go to the file for a cell's content.
pub fn error_row(num_columns: usize) -> Row {
    let mut row = vec![CellValue::Empty; num_columns];
    if let Some(first) = row.first_mut() {
        *first = "<decode error>".into();
    }
    row
}

/// A cell the user acted on: its value plus where it sits in the table, so a
/// view can go back to the file for content the row cache did not keep.
#[derive(Debug, Clone)]
pub struct CellRef {
    pub row: usize,
    pub column: usize,
    pub value: CellValue,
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
            Self::Int { value, .. } => write!(f, "{}", value),
            Self::UInt { value, .. } => write!(f, "{}", value),
            Self::Float32(value) => write!(f, "{}", value),
            Self::Float64(value) => write!(f, "{}", value),
        }
    }
}

impl fmt::Display for CellBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // The same rule for every file format: short values as hex,
            // anything longer as a size hint — dumping large blobs into the
            // UI is unreadable and expensive
            Self::Inline(bytes) if !self.shows_size() => {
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
        Self::Text(Arc::from(value))
    }
}

impl From<String> for CellValue {
    fn from(value: String) -> Self {
        Self::Text(Arc::from(value))
    }
}

impl CellValue {
    /// A signed integer whose width the source states separately — Parquet
    /// widens every integer column to i64 while its schema still says INT32.
    pub fn int(value: i64, width: IntWidth) -> Self {
        Self::Number(Number::Int { value, width })
    }

    /// An unsigned integer at a stated width, as [`CellValue::int`].
    pub fn uint(value: u64, width: IntWidth) -> Self {
        Self::Number(Number::UInt { value, width })
    }
}

/// Integers convert at the width of the type they come from, so a source
/// that reads a value as `i32` records a four-byte value without saying so
/// twice.
macro_rules! int_from {
    ($($type:ty => $constructor:ident($cast:ty), $width:expr;)*) => {
        $(impl From<$type> for CellValue {
            fn from(value: $type) -> Self {
                Self::$constructor(value as $cast, $width)
            }
        })*
    };
}

int_from! {
    i8 => int(i64), IntWidth::Bits8;
    i16 => int(i64), IntWidth::Bits16;
    i32 => int(i64), IntWidth::Bits32;
    i64 => int(i64), IntWidth::Bits64;
    u8 => uint(u64), IntWidth::Bits8;
    u16 => uint(u64), IntWidth::Bits16;
    u32 => uint(u64), IntWidth::Bits32;
    u64 => uint(u64), IntWidth::Bits64;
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
    fn test_size_hint_asks_for_room_beyond_its_own_size() {
        // Every hint in a column asks for the same room, so a column fitted
        // on small blobs still shows the seven-digit sizes lower down
        let small = CellValue::from(&[0u8; 33][..]);
        assert_eq!(small.to_string(), "<33 bytes>");
        assert_eq!(small.display_width(64), "<9999999 bytes>".len());
    }

    #[test]
    fn test_hex_is_measured_as_rendered() {
        let cell = CellValue::from(&[0x5au8; 8][..]);
        assert_eq!(cell.display_width(64), 16);
    }

    #[test]
    fn test_wide_glyphs_ask_for_twice_the_room() {
        assert_eq!(CellValue::from("漢字").display_width(64), 4);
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
    fn test_cloning_a_text_cell_shares_its_text() {
        // A row is cloned to reach the view on every frame, and again into
        // every cell's messages; copying the text there is what stops a
        // table with large values from scrolling at all
        let cell = CellValue::from("x".repeat(4096));
        let copy = cell.clone();

        let (CellValue::Text(original), CellValue::Text(cloned)) = (cell, copy) else {
            panic!("not text");
        };
        assert!(Arc::ptr_eq(&original, &cloned));
    }

    #[test]
    fn test_a_cell_renders_only_what_it_can_show() {
        let cell = CellValue::from("x".repeat(10_000));
        assert_eq!(cell.cell_text(64).len(), 64);
        // Short values are untouched, and so is everything with no text of
        // its own to cut
        assert_eq!(CellValue::from("short").cell_text(64), "short");
        assert_eq!(CellValue::from(42i64).cell_text(64), "42");
    }

    #[test]
    fn test_a_multi_line_value_previews_on_one_line() {
        // Laid out as it is, this value is three rows tall and the rows under
        // it are three rows out of place
        let cell = CellValue::from("<?xml version=\"1.0\"?>\n  <root>\n    <item>x</item>");

        assert_eq!(
            cell.cell_text(64),
            "<?xml version=\"1.0\"?> <root> <item>x</item>"
        );
    }

    #[test]
    fn test_a_break_between_words_stays_a_gap() {
        // Dropping the break instead of standing in for it would run the
        // words either side of it together
        assert_eq!(CellValue::from("first\nsecond").cell_text(64), "first second");
        assert_eq!(CellValue::from("first \t\r\n  second").cell_text(64), "first second");
    }

    #[test]
    fn test_a_preview_starts_at_the_value() {
        // Indentation in front would push the text off the edge it is
        // aligned to, and show as a cell that starts empty
        assert_eq!(CellValue::from("\n\n   indented").cell_text(64), "indented");
    }

    #[test]
    fn test_control_characters_are_left_out_of_a_preview() {
        // Half an escape sequence in a cell renders as boxes at best
        let cell = CellValue::from("before\u{0}\u{1b}[31mafter");

        assert_eq!(cell.cell_text(64), "before[31mafter");
    }

    #[test]
    fn test_the_value_itself_keeps_its_lines() {
        // The preview is the table's business; every other reader of the
        // value — the detail window, the clipboard, a save — gets the value
        let cell = CellValue::from("first\nsecond");

        assert_eq!(cell.to_string(), "first\nsecond");
        assert_eq!(cell.as_text().unwrap(), "first\nsecond");
        assert_eq!(cell.clipboard_text().unwrap(), "first\nsecond");
        assert_eq!(cell.file_bytes().as_ref(), b"first\nsecond");
    }

    #[test]
    fn test_a_preview_reads_no_more_than_it_has_to() {
        // The cap is on what is read, not on what comes back: this runs for
        // every cell on screen on every frame
        let cell = CellValue::from(format!("{}tail", "\n".repeat(1_000_000)));

        assert_eq!(cell.cell_text(64), "");
    }

    #[test]
    fn test_a_cell_is_cut_between_characters() {
        // Cutting inside one would panic on the slice
        let cell = CellValue::from("é".repeat(100));
        let shown = cell.cell_text(10);

        assert_eq!(shown.chars().count(), 10);
        assert_eq!(shown, "é".repeat(10));
    }

    #[test]
    fn test_binary_has_no_text_form() {
        // Its hex digits are a byte view, not a text rendering
        assert_eq!(CellValue::from(&[0x01u8, 0xab][..]).as_text(), None);
        assert_eq!(CellValue::from("text").as_text(), Some("text".to_string()));
        assert_eq!(CellValue::from(42i64).as_text(), Some("42".to_string()));
    }

    #[test]
    fn test_size_only_binary_is_inspectable_but_not_copyable() {
        // The detail window can read the content from the file; the
        // clipboard has nothing to take until it does
        let cell = CellValue::Bytes(CellBytes::Size(4096));
        assert!(cell.is_inspectable());
        assert!(cell.needs_full_read());
        assert!(!cell.has_content());
    }

    #[test]
    fn test_cells_without_a_value_are_not_inspectable() {
        assert!(!CellValue::Empty.is_inspectable());
        assert!(!CellValue::Pending.is_inspectable());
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
    fn test_raw_bytes_of_text_is_its_utf8() {
        assert_eq!(CellValue::from("héllo").raw_bytes().as_ref(), "héllo".as_bytes());
    }

    #[test]
    fn test_file_bytes_of_a_number_are_its_digits() {
        // What the table shows, not the machine bytes the hex tab shows
        assert_eq!(CellValue::from(9999999999i64).file_bytes().as_ref(), b"9999999999");
        assert_eq!(CellValue::from(0.1f32).file_bytes().as_ref(), b"0.1");
    }

    #[test]
    fn test_file_bytes_of_binary_are_the_bytes_themselves() {
        // A blob has no text form, so it saves as what the file holds
        let cell = CellValue::from(&[0x01u8, 0xab][..]);
        assert_eq!(cell.file_bytes().as_ref(), &[0x01, 0xab]);
    }

    #[test]
    fn test_file_bytes_of_text_are_its_utf8() {
        assert_eq!(CellValue::from("héllo").file_bytes().as_ref(), "héllo".as_bytes());
    }

    #[test]
    fn test_raw_bytes_of_number_are_big_endian() {
        assert_eq!(
            CellValue::from(123i64).raw_bytes().as_ref(),
            &[0, 0, 0, 0, 0, 0, 0, 0x7b]
        );
    }

    #[test]
    fn test_raw_bytes_of_number_keep_its_declared_width() {
        // An INT32 is four bytes, however wide the i64 carrying it is
        assert_eq!(CellValue::from(123i32).raw_bytes().as_ref(), &[0, 0, 0, 0x7b]);
        assert_eq!(CellValue::from(123i16).raw_bytes().as_ref(), &[0, 0x7b]);
        assert_eq!(CellValue::from(123i8).raw_bytes().as_ref(), &[0x7b]);
        assert_eq!(CellValue::from(u32::MAX).raw_bytes().as_ref(), &[0xff; 4]);
    }

    #[test]
    fn test_raw_bytes_of_negative_number_are_two_complement_at_width() {
        assert_eq!(CellValue::from(-2i32).raw_bytes().as_ref(), &[0xff, 0xff, 0xff, 0xfe]);
    }

    #[test]
    fn test_raw_bytes_of_floats_are_ieee_754() {
        assert_eq!(
            CellValue::from(1.0f32).raw_bytes().as_ref(),
            &[0x3f, 0x80, 0x00, 0x00]
        );
        assert_eq!(CellValue::from(1.0f64).raw_bytes().len(), 8);
    }

    #[test]
    fn test_raw_bytes_of_a_csv_number_are_its_digits() {
        // CSV holds numbers as text, and that text is what the file has
        assert_eq!(CellValue::from("123").raw_bytes().as_ref(), b"123");
    }

    #[test]
    fn test_raw_bytes_of_size_only_binary_are_empty() {
        // The content was never kept; the detail view reads it from the file
        assert!(CellValue::Bytes(CellBytes::Size(4096)).raw_bytes().is_empty());
    }

    #[test]
    fn test_raw_bytes_of_binary_are_the_stored_bytes() {
        // Not the hex text the cell renders — the bytes behind it
        let cell = CellValue::from(&[0x01u8, 0xab][..]);
        assert_eq!(cell.raw_bytes().as_ref(), &[0x01, 0xab]);
    }

    #[test]
    fn test_raw_bytes_without_content_are_empty() {
        assert!(CellValue::Empty.raw_bytes().is_empty());
        assert!(CellValue::Pending.raw_bytes().is_empty());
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

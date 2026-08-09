//! The classic offset / hex / ASCII dump, as printed by `hexdump -C`.
//!
//! Rendered a slice of lines at a time rather than as one string: a value can
//! be gigabytes, and its dump four times that. The viewport asks for the
//! lines it is about to show, which costs the same whatever the value's size.

use std::fmt::Write;

/// Bytes per group. Eight is what every other hex dumper prints, and the
/// value of this view is that it looks like the ones people already read.
const GROUP: usize = 8;

/// Characters one group costs: the space that separates it, then two hex
/// digits and a space per byte, and one column per byte in the ASCII half.
const GROUP_CHARS: usize = 1 + GROUP * 3 + GROUP;

/// Characters a line costs besides its groups: the space after the offset,
/// the space before the ASCII half, and the pipes around it.
const FRAME_CHARS: usize = 4;

/// Narrowest offset column. Wider values widen it rather than losing the
/// alignment that makes the dump readable.
const MIN_OFFSET_DIGITS: usize = 8;

/// Bytes on one dump line.
///
/// Always whole groups, and an even number of them: a dump is read by
/// counting columns off the halves of a line, and an odd number of groups
/// leaves no middle to count from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineWidth(usize);

impl LineWidth {
    /// The classic sixteen bytes — the two groups `hexdump -C` prints, and
    /// the narrowest this view goes.
    pub const CLASSIC: Self = Self(2 * GROUP);

    /// The widest line that fits `columns` characters of a dump of `len`
    /// bytes.
    ///
    /// Never narrower than [`Self::CLASSIC`]: a window too narrow for even
    /// one line scrolls sideways, rather than showing a dump nobody would
    /// recognise.
    pub fn fitting(columns: usize, len: usize) -> Self {
        let room = columns.saturating_sub(offset_digits(len) + FRAME_CHARS);
        let pairs = room / (2 * GROUP_CHARS);
        Self(pairs.max(1) * 2 * GROUP)
    }

    pub fn bytes(self) -> usize {
        self.0
    }

    fn groups(self) -> usize {
        self.0 / GROUP
    }

    /// Characters a line takes with `digits` of offset — the inverse of
    /// [`Self::fitting`], and how a caller sizes the space one needs.
    fn columns(self, digits: usize) -> usize {
        digits + FRAME_CHARS + self.groups() * GROUP_CHARS
    }
}

/// How many lines the dump of `len` bytes has.
pub fn line_count(len: usize, width: LineWidth) -> usize {
    len.div_ceil(width.bytes())
}

/// Render lines `[from..from + count)` of `bytes` as a dump.
///
/// Offsets are absolute, so a slice of lines reads the same as it would in
/// the middle of the whole dump.
pub fn lines(bytes: &[u8], from: usize, count: usize, width: LineWidth) -> String {
    let start = from * width.bytes();
    if start >= bytes.len() {
        return String::new();
    }
    let end = start
        .saturating_add(count * width.bytes())
        .min(bytes.len());
    let digits = offset_digits(bytes.len());

    let mut out = String::with_capacity(count * (width.columns(digits) + 1));
    for (index, chunk) in bytes[start..end].chunks(width.bytes()).enumerate() {
        write_line(&mut out, start + index * width.bytes(), chunk, digits, width);
    }
    out
}

/// The whole dump, for callers that need it as one string — the clipboard,
/// mostly. Anything past `max_bytes` is left out with a note saying so: a
/// clipboard is not the place to put a gigabyte.
pub fn dump(bytes: &[u8], max_bytes: usize, width: LineWidth) -> String {
    let shown = &bytes[..bytes.len().min(max_bytes)];
    let mut out = lines(shown, 0, line_count(shown.len(), width), width);
    if bytes.len() > shown.len() {
        let _ = writeln!(out, "… {} more bytes not shown", bytes.len() - shown.len());
    }
    out
}

/// Hex digits needed to address the last byte of a dump of `len` bytes.
fn offset_digits(len: usize) -> usize {
    let digits = format!("{:x}", len.saturating_sub(1)).len();
    digits.max(MIN_OFFSET_DIGITS)
}

fn write_line(out: &mut String, offset: usize, chunk: &[u8], digits: usize, width: LineWidth) {
    let _ = write!(out, "{:0digits$x} ", offset, digits = digits);

    for column in 0..width.bytes() {
        if column % GROUP == 0 {
            out.push(' ');
        }
        match chunk.get(column) {
            Some(byte) => {
                let _ = write!(out, "{:02x} ", byte);
            }
            // A short final line keeps the ASCII column where the lines
            // above it put it
            None => out.push_str("   "),
        }
    }

    out.push(' ');
    out.push('|');
    out.extend(chunk.iter().map(|byte| printable(*byte)));
    out.push('|');
    out.push('\n');
}

/// Bytes outside printable ASCII render as a dot: the column is there to
/// spot text inside binary, not to reproduce it.
fn printable(byte: u8) -> char {
    match byte {
        0x20..=0x7e => byte as char,
        _ => '.',
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDE: LineWidth = LineWidth(4 * GROUP);

    /// Every line of a value that fits in one call.
    fn dump_all(bytes: &[u8]) -> String {
        let width = LineWidth::CLASSIC;
        lines(bytes, 0, line_count(bytes.len(), width), width)
    }

    #[test]
    fn test_full_line_matches_classic_layout() {
        assert_eq!(
            dump_all(b"Hello, hex dump!"),
            "00000000  48 65 6c 6c 6f 2c 20 68  65 78 20 64 75 6d 70 21  |Hello, hex dump!|\n"
        );
    }

    #[test]
    fn test_offsets_count_in_line_width() {
        let offsets: Vec<String> = dump_all(&[0u8; 33])
            .lines()
            .map(|line| line[..8].to_string())
            .collect();
        assert_eq!(offsets, ["00000000", "00000010", "00000020"]);
    }

    #[test]
    fn test_a_wider_line_holds_more_groups() {
        let bytes: Vec<u8> = (0..64).collect();
        let dump = lines(&bytes, 0, line_count(bytes.len(), WIDE), WIDE);

        assert_eq!(dump.lines().count(), 2);
        // Offsets count in the width being rendered, not in sixteens
        assert!(dump.lines().nth(1).unwrap().starts_with("00000020"), "{}", dump);
        // A whole line's worth of bytes in the ascii column
        let ascii = dump.lines().next().unwrap().rsplit('|').nth(1).unwrap();
        assert_eq!(ascii.chars().count(), WIDE.bytes());
    }

    #[test]
    fn test_short_last_line_keeps_ascii_column_aligned() {
        let dump = dump_all(b"0123456789abcdefgh");
        let ascii_column: Vec<usize> = dump
            .lines()
            .map(|line| line.find('|').expect("no ascii column"))
            .collect();
        assert_eq!(ascii_column[0], ascii_column[1]);
    }

    #[test]
    fn test_a_short_last_wide_line_stays_aligned() {
        let bytes: Vec<u8> = (0..40).collect();
        let dump = lines(&bytes, 0, line_count(bytes.len(), WIDE), WIDE);
        let ascii_column: Vec<usize> = dump
            .lines()
            .map(|line| line.find('|').expect("no ascii column"))
            .collect();
        assert_eq!(ascii_column[0], ascii_column[1]);
    }

    #[test]
    fn test_non_printable_bytes_show_as_dots() {
        let dump = dump_all(&[0x00, 0x41, 0x1f, 0x7f, 0xff]);
        assert!(dump.ends_with("|.A...|\n"), "{}", dump);
    }

    #[test]
    fn test_empty_input_dumps_nothing() {
        assert_eq!(dump_all(b""), "");
    }

    #[test]
    fn test_line_count_rounds_up() {
        let width = LineWidth::CLASSIC;
        assert_eq!(line_count(0, width), 0);
        assert_eq!(line_count(1, width), 1);
        assert_eq!(line_count(16, width), 1);
        assert_eq!(line_count(17, width), 2);
        assert_eq!(line_count(17, WIDE), 1);
    }

    #[test]
    fn test_lines_render_the_asked_for_slice() {
        let bytes: Vec<u8> = (0..64).collect();
        let middle = lines(&bytes, 2, 1, LineWidth::CLASSIC);

        // Absolute offsets, so the slice reads as part of the whole dump
        assert!(middle.starts_with("00000020  20 21 22 "), "{}", middle);
        assert_eq!(middle.lines().count(), 1);
    }

    #[test]
    fn test_lines_past_the_end_are_empty() {
        assert_eq!(lines(&[0u8; 16], 5, 10, LineWidth::CLASSIC), "");
    }

    #[test]
    fn test_lines_stop_at_the_end() {
        // Asking for more lines than remain yields only the ones that exist
        assert_eq!(
            lines(&[0u8; 20], 0, 100, LineWidth::CLASSIC).lines().count(),
            2
        );
    }

    #[test]
    fn test_offset_column_widens_past_four_gigabytes() {
        // Not run over real data of that size: only the column width is
        // under test, and it is derived from the length alone
        assert_eq!(offset_digits(0), 8);
        // The last byte of a 4 GiB value sits at 0xffffffff, still eight
        // digits; one byte more needs a ninth
        assert_eq!(offset_digits(0x1_0000_0000), 8);
        assert_eq!(offset_digits(0x1_0000_0001), 9);
    }

    #[test]
    fn test_dump_truncates_for_the_clipboard() {
        let dump = dump(&[0u8; 64], 32, LineWidth::CLASSIC);
        assert_eq!(dump.lines().count(), 3);
        assert_eq!(dump.lines().last(), Some("… 32 more bytes not shown"));
    }

    #[test]
    fn test_dump_within_the_limit_says_nothing_extra() {
        let dump = dump(&[0u8; 32], 1024, LineWidth::CLASSIC);
        assert_eq!(dump.lines().count(), 2);
    }

    #[test]
    fn test_a_line_fits_the_columns_it_was_measured_for() {
        for columns in [0, 40, 78, 100, 143, 144, 500] {
            let width = LineWidth::fitting(columns, 1024);
            let rendered = lines(&[0u8; 4096], 0, 1, width);
            let laid_out = rendered.lines().next().unwrap().chars().count();

            assert_eq!(laid_out, width.columns(offset_digits(4096)));
            // Whatever was asked for, a line never overflows it unless even
            // the classic width could not fit
            assert!(
                laid_out <= columns.max(width.columns(8)) || width == LineWidth::CLASSIC,
                "{} columns produced a {}-column line",
                columns,
                laid_out
            );
        }
    }

    #[test]
    fn test_only_even_numbers_of_groups_are_used() {
        // A dump is read off the halves of a line; three groups have no
        // middle to count from
        for columns in 0..800 {
            let groups = LineWidth::fitting(columns, 1024).groups();
            assert_eq!(groups % 2, 0, "{} columns gave {} groups", columns, groups);
            assert!(groups >= 2);
        }
    }

    #[test]
    fn test_wider_windows_fit_more_groups() {
        // The classic layout needs 78 columns; each further pair of groups
        // needs 66 more
        assert_eq!(LineWidth::fitting(78, 1024), LineWidth::CLASSIC);
        assert_eq!(LineWidth::fitting(143, 1024), LineWidth::CLASSIC);
        assert_eq!(LineWidth::fitting(144, 1024), WIDE);
        assert_eq!(LineWidth::fitting(1000, 1024).bytes(), 28 * GROUP);
    }
}

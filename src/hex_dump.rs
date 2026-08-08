//! The classic offset / hex / ASCII dump, as printed by `hexdump -C`.
//!
//! Rendered a slice of lines at a time rather than as one string: a value can
//! be gigabytes, and its dump four times that. The viewport asks for the
//! lines it is about to show, which costs the same whatever the value's size.

use std::fmt::Write;

/// Bytes per line. Sixteen is what every other hex dumper prints, and the
/// value of this view is that it looks like the ones people already read.
pub const LINE_WIDTH: usize = 16;

/// Hex bytes are printed in two groups of this size, so the eye can count
/// columns without following the offsets.
const GROUP: usize = 8;

/// Narrowest offset column. Wider values widen it rather than losing the
/// alignment that makes the dump readable.
const MIN_OFFSET_DIGITS: usize = 8;

/// How many lines the dump of `len` bytes has.
pub fn line_count(len: usize) -> usize {
    len.div_ceil(LINE_WIDTH)
}

/// Render lines `[from..from + count)` of `bytes` as a dump.
///
/// Offsets are absolute, so a slice of lines reads the same as it would in
/// the middle of the whole dump.
pub fn lines(bytes: &[u8], from: usize, count: usize) -> String {
    let start = from * LINE_WIDTH;
    if start >= bytes.len() {
        return String::new();
    }
    let end = start.saturating_add(count * LINE_WIDTH).min(bytes.len());
    let digits = offset_digits(bytes.len());

    // Offset, three chars per hex byte, the ASCII column and separators
    let mut out = String::with_capacity(count * (digits + 4 * LINE_WIDTH + 6));
    for (index, chunk) in bytes[start..end].chunks(LINE_WIDTH).enumerate() {
        write_line(&mut out, start + index * LINE_WIDTH, chunk, digits);
    }
    out
}

/// The whole dump, for callers that need it as one string — the clipboard,
/// mostly. Anything past `max_bytes` is left out with a note saying so: a
/// clipboard is not the place to put a gigabyte.
pub fn dump(bytes: &[u8], max_bytes: usize) -> String {
    let shown = &bytes[..bytes.len().min(max_bytes)];
    let mut out = lines(shown, 0, line_count(shown.len()));
    if bytes.len() > shown.len() {
        let _ = writeln!(out, "… {} more bytes not shown", bytes.len() - shown.len());
    }
    out
}

/// Hex digits needed to address the last line of a dump of `len` bytes.
fn offset_digits(len: usize) -> usize {
    let last_offset = len.saturating_sub(1) & !(LINE_WIDTH - 1);
    let digits = format!("{:x}", last_offset).len();
    digits.max(MIN_OFFSET_DIGITS)
}

fn write_line(out: &mut String, offset: usize, chunk: &[u8], digits: usize) {
    let _ = write!(out, "{:0digits$x} ", offset, digits = digits);

    for column in 0..LINE_WIDTH {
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

    /// Every line of a value that fits in one call.
    fn dump_all(bytes: &[u8]) -> String {
        lines(bytes, 0, line_count(bytes.len()))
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
    fn test_short_last_line_keeps_ascii_column_aligned() {
        let dump = dump_all(b"0123456789abcdefgh");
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
        assert_eq!(line_count(0), 0);
        assert_eq!(line_count(1), 1);
        assert_eq!(line_count(16), 1);
        assert_eq!(line_count(17), 2);
    }

    #[test]
    fn test_lines_render_the_asked_for_slice() {
        let bytes: Vec<u8> = (0..64).collect();
        let middle = lines(&bytes, 2, 1);

        // Absolute offsets, so the slice reads as part of the whole dump
        assert!(middle.starts_with("00000020  20 21 22 "), "{}", middle);
        assert_eq!(middle.lines().count(), 1);
    }

    #[test]
    fn test_lines_past_the_end_are_empty() {
        assert_eq!(lines(&[0u8; 16], 5, 10), "");
    }

    #[test]
    fn test_lines_stop_at_the_end() {
        // Asking for more lines than remain yields only the ones that exist
        assert_eq!(lines(&[0u8; 20], 0, 100).lines().count(), 2);
    }

    #[test]
    fn test_offset_column_widens_past_four_gigabytes() {
        // Not run over real data of that size: only the column width is
        // under test, and it is derived from the length alone
        assert_eq!(offset_digits(0), 8);
        // The last line of a 4 GiB value starts at 0xfffffff0, still eight
        // digits; one byte more needs a ninth
        assert_eq!(offset_digits(0x1_0000_0000), 8);
        assert_eq!(offset_digits(0x1_0000_0001), 9);
    }

    #[test]
    fn test_dump_truncates_for_the_clipboard() {
        let dump = dump(&[0u8; 64], 32);
        assert_eq!(dump.lines().count(), 3);
        assert_eq!(dump.lines().last(), Some("… 32 more bytes not shown"));
    }

    #[test]
    fn test_dump_within_the_limit_says_nothing_extra() {
        let dump = dump(&[0u8; 32], 1024);
        assert_eq!(dump.lines().count(), 2);
    }
}

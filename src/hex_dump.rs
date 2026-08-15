//! The classic offset / hex / ASCII dump, as printed by `hexdump -C`.
//!
//! Rendered a slice of lines at a time rather than as one string: a value can
//! be gigabytes, and its dump four times that. The viewport asks for the
//! lines it is about to show, which costs the same whatever the value's size.

use std::fmt::Write;

/// Bytes per group. Eight is what every other hex dumper prints, and the
/// value of this view is that it looks like the ones people already read.
const GROUP: usize = 8;

/// Characters one group costs on a tight line: the space that separates it,
/// then two hex digits and a space per byte, and one column per byte in the
/// ASCII half.
const GROUP_CHARS: usize = 1 + GROUP * 3 + GROUP;

/// Characters a tight line costs besides its groups: the space after the
/// offset, the space before the ASCII half, and the pipes around it.
const FRAME_CHARS: usize = 4;

/// Narrowest offset column. Wider values widen it rather than losing the
/// alignment that makes the dump readable.
const MIN_OFFSET_DIGITS: usize = 8;

/// The blank columns between the parts of a dump line.
///
/// `between_bytes` is what a whole group spends on the gaps inside it rather
/// than the width of one of them, because a line has to stretch in steps of
/// one character and raising every byte gap at once costs a character per
/// byte — more, on a wide line, than a window ever has spare.
///
/// Doubles as how spare width is shared out, where the same four numbers are
/// relative weights rather than characters — see [`SPREAD`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Gaps {
    after_offset: usize,
    between_bytes: usize,
    between_groups: usize,
    before_ascii: usize,
}

/// The gaps `hexdump -C` prints, and what a line starts from before any
/// spare width is shared out.
const TIGHT: Gaps = Gaps {
    after_offset: 2,
    between_bytes: GROUP - 1,
    between_groups: 2,
    before_ascii: 2,
};

/// How a line's spare width is shared out between its gaps.
///
/// Weighted so a stretched line still reads as groups of eight: the seams
/// between groups take four times what one gap inside a group does — a
/// group's whole budget is [`GROUP`] `- 1` of those — and the halves of the
/// line drift apart faster than either half loosens.
const SPREAD: Gaps = Gaps {
    after_offset: 2,
    between_bytes: GROUP - 1,
    between_groups: 4,
    before_ascii: 4,
};

/// The order the gaps inside a group take an extra character in, as the
/// budget for them stretches past what divides evenly.
///
/// The middle gap first, then the quarters, then the rest: a group that has
/// to loosen falls into halves the eye can count off, for the same reason a
/// line is made of an even number of groups. Read as the rank of gap 1
/// through gap 7 — the middle one, gap 4, goes first.
const GAP_ORDER: [usize; GROUP - 1] = [3, 1, 4, 0, 5, 2, 6];

impl Gaps {
    /// Each kind of gap multiplied by its counterpart in `other`, summed.
    ///
    /// Counts against widths give the characters a line spends on gaps;
    /// counts against [`SPREAD`] give the shares its spare width divides into.
    fn dot(self, other: Self) -> usize {
        self.after_offset * other.after_offset
            + self.between_bytes * other.between_bytes
            + self.between_groups * other.between_groups
            + self.before_ascii * other.before_ascii
    }
}

/// How one dump line is laid out: the bytes on it, and the blanks between
/// them.
///
/// Always whole groups, and an even number of them: a dump is read by
/// counting columns off the halves of a line, and an odd number of groups
/// leaves no middle to count from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineLayout {
    bytes: usize,
    gaps: Gaps,
}

impl LineLayout {
    /// The classic sixteen bytes at the classic spacing — what `hexdump -C`
    /// prints, and the narrowest this view goes.
    pub const CLASSIC: Self = Self {
        bytes: 2 * GROUP,
        gaps: TIGHT,
    };

    /// The layout that fills `columns` characters with a dump of `len` bytes.
    ///
    /// As many groups as fit, and then the width they leave over spread
    /// between them. Without that spreading a window would hold its columns
    /// still while a growing margin collected on the right, until a whole
    /// pair of groups fit at once and the whole dump jumped; with it, a
    /// window that grows by a pixel moves a column by a space.
    ///
    /// Never narrower than [`Self::CLASSIC`]: a window too narrow for even
    /// one line scrolls sideways, rather than showing a dump nobody would
    /// recognise.
    pub fn fitting(columns: usize, len: usize) -> Self {
        let digits = offset_digits(len);
        let room = columns.saturating_sub(digits + FRAME_CHARS);
        let pairs = (room / (2 * GROUP_CHARS)).max(1);

        let mut layout = Self {
            bytes: pairs * 2 * GROUP,
            gaps: TIGHT,
        };
        layout.spread(columns, digits);
        layout
    }

    pub fn bytes(self) -> usize {
        self.bytes
    }

    fn groups(self) -> usize {
        self.bytes / GROUP
    }

    /// How many gaps of each kind the line has — one budget for the bytes of
    /// each group, rather than one per gap between them.
    fn gap_counts(self) -> Gaps {
        Gaps {
            after_offset: 1,
            between_bytes: self.groups(),
            between_groups: self.groups() - 1,
            before_ascii: 1,
        }
    }

    /// The gap before byte `index` of a group, counting the first byte as
    /// one.
    ///
    /// The group's budget shared over its gaps as evenly as it divides, and
    /// what is left over handed out in [`GAP_ORDER`] — so a gap only ever
    /// widens as the window does, and every group looks like every other.
    fn byte_gap(self, index: usize) -> usize {
        let budget = self.gaps.between_bytes;
        let even = budget / (GROUP - 1);
        even + usize::from(GAP_ORDER[index - 1] < budget % (GROUP - 1))
    }

    /// Characters a line takes with `digits` of offset — the inverse of
    /// [`Self::fitting`], and how a caller sizes the space one needs.
    fn columns(self, digits: usize) -> usize {
        // Two hex digits and one ASCII column per byte, plus the pipes
        digits + self.gaps.dot(self.gap_counts()) + self.bytes * 3 + 2
    }

    /// Widen the gaps until the line fills `columns`.
    fn spread(&mut self, columns: usize, digits: usize) {
        let slack = columns.saturating_sub(self.columns(digits));
        let shares = self.gap_counts().dot(SPREAD);

        self.gaps.after_offset += slack * SPREAD.after_offset / shares;
        self.gaps.between_bytes += slack * SPREAD.between_bytes / shares;
        self.gaps.between_groups += slack * SPREAD.between_groups / shares;
        self.gaps.before_ascii += slack * SPREAD.before_ascii / shares;

        // Shares round down, and what they leave goes where a stray character
        // reads as nothing at all: the gutter before the ASCII half. That
        // keeps the ASCII half against the right edge of the window while the
        // hex columns, which have to move evenly, move a space at a time.
        self.gaps.before_ascii += columns.saturating_sub(self.columns(digits));
    }
}

/// How many lines the dump of `len` bytes has.
pub fn line_count(len: usize, layout: LineLayout) -> usize {
    len.div_ceil(layout.bytes())
}

/// Render lines `[from..from + count)` of `bytes` as a dump.
///
/// Offsets are absolute, so a slice of lines reads the same as it would in
/// the middle of the whole dump.
pub fn lines(bytes: &[u8], from: usize, count: usize, layout: LineLayout) -> String {
    let start = from * layout.bytes();
    if start >= bytes.len() {
        return String::new();
    }
    let end = start
        .saturating_add(count * layout.bytes())
        .min(bytes.len());
    let digits = offset_digits(bytes.len());

    let mut out = String::with_capacity(count * (layout.columns(digits) + 1));
    for (index, chunk) in bytes[start..end].chunks(layout.bytes()).enumerate() {
        write_line(
            &mut out,
            start + index * layout.bytes(),
            chunk,
            digits,
            layout,
        );
    }
    out
}

/// The whole dump, for callers that need it as one string — the clipboard,
/// mostly. Anything past `max_bytes` is left out with a note saying so: a
/// clipboard is not the place to put a gigabyte.
pub fn dump(bytes: &[u8], max_bytes: usize, layout: LineLayout) -> String {
    let shown = &bytes[..bytes.len().min(max_bytes)];
    let mut out = lines(shown, 0, line_count(shown.len(), layout), layout);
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

fn write_line(out: &mut String, offset: usize, chunk: &[u8], digits: usize, layout: LineLayout) {
    let gaps = layout.gaps;
    let _ = write!(out, "{:0digits$x}", offset, digits = digits);
    pad(out, gaps.after_offset);

    for column in 0..layout.bytes() {
        match column % GROUP {
            0 if column > 0 => pad(out, gaps.between_groups),
            0 => {}
            index => pad(out, layout.byte_gap(index)),
        }
        match chunk.get(column) {
            Some(byte) => {
                let _ = write!(out, "{:02x}", byte);
            }
            // A short final line keeps the ASCII column where the lines
            // above it put it
            None => pad(out, 2),
        }
    }

    pad(out, gaps.before_ascii);
    out.push('|');
    out.extend(chunk.iter().map(|byte| printable(*byte)));
    out.push('|');
    out.push('\n');
}

fn pad(out: &mut String, spaces: usize) {
    for _ in 0..spaces {
        out.push(' ');
    }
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

    const WIDE: LineLayout = LineLayout {
        bytes: 4 * GROUP,
        gaps: TIGHT,
    };

    /// Every line of a value that fits in one call.
    fn dump_all(bytes: &[u8]) -> String {
        let layout = LineLayout::CLASSIC;
        lines(bytes, 0, line_count(bytes.len(), layout), layout)
    }

    /// The line of `bytes` bytes at the classic spacing — where every layout
    /// starts before spare width is shared out.
    fn tight(bytes: usize) -> LineLayout {
        LineLayout { bytes, gaps: TIGHT }
    }

    /// The one line a dump of `len` bytes lays out in `columns` characters.
    fn fitted_line(columns: usize, len: usize) -> String {
        let layout = LineLayout::fitting(columns, len);
        lines(&vec![0u8; len], 0, 1, layout).trim_end().to_string()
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
        let width = LineLayout::CLASSIC;
        assert_eq!(line_count(0, width), 0);
        assert_eq!(line_count(1, width), 1);
        assert_eq!(line_count(16, width), 1);
        assert_eq!(line_count(17, width), 2);
        assert_eq!(line_count(17, WIDE), 1);
    }

    #[test]
    fn test_lines_render_the_asked_for_slice() {
        let bytes: Vec<u8> = (0..64).collect();
        let middle = lines(&bytes, 2, 1, LineLayout::CLASSIC);

        // Absolute offsets, so the slice reads as part of the whole dump
        assert!(middle.starts_with("00000020  20 21 22 "), "{}", middle);
        assert_eq!(middle.lines().count(), 1);
    }

    #[test]
    fn test_lines_past_the_end_are_empty() {
        assert_eq!(lines(&[0u8; 16], 5, 10, LineLayout::CLASSIC), "");
    }

    #[test]
    fn test_lines_stop_at_the_end() {
        // Asking for more lines than remain yields only the ones that exist
        assert_eq!(
            lines(&[0u8; 20], 0, 100, LineLayout::CLASSIC).lines().count(),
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
        let dump = dump(&[0u8; 64], 32, LineLayout::CLASSIC);
        assert_eq!(dump.lines().count(), 3);
        assert_eq!(dump.lines().last(), Some("… 32 more bytes not shown"));
    }

    #[test]
    fn test_dump_within_the_limit_says_nothing_extra() {
        let dump = dump(&[0u8; 32], 1024, LineLayout::CLASSIC);
        assert_eq!(dump.lines().count(), 2);
    }

    #[test]
    fn test_a_line_fills_the_columns_it_was_measured_for() {
        // Every width between one pair of groups and the next is spent on
        // the line, rather than collecting as a margin on the right
        for columns in 78..400 {
            assert_eq!(
                fitted_line(columns, 4096).chars().count(),
                columns,
                "at {} columns",
                columns
            );
        }
    }

    #[test]
    fn test_a_line_too_narrow_to_fit_stays_classic() {
        // Nothing to spread, and nothing to lose the classic layout over:
        // the window scrolls sideways instead
        for columns in [0, 40, 77] {
            assert_eq!(fitted_line(columns, 4096), fitted_line(78, 4096));
        }
    }

    #[test]
    fn test_columns_only_ever_move_right_as_a_window_grows() {
        // What makes a drag look continuous: within one line width every hex
        // column drifts right a space at a time and never snaps back
        let mut previous = LineLayout::fitting(144, 1024);
        for columns in 145..210 {
            let layout = LineLayout::fitting(columns, 1024);

            assert_eq!(layout.bytes(), previous.bytes());
            assert!(layout.gaps.after_offset >= previous.gaps.after_offset);
            assert!(layout.gaps.between_bytes >= previous.gaps.between_bytes);
            assert!(layout.gaps.between_groups >= previous.gaps.between_groups);
            previous = layout;
        }
    }

    #[test]
    fn test_a_seam_is_never_narrower_than_a_gap_inside_a_group() {
        // However far a line is stretched it still has to read as groups of
        // eight, which it stops doing the moment its seams stop standing out
        for columns in 78..1200 {
            let layout = LineLayout::fitting(columns, 1024);
            let widest = (1..GROUP).map(|index| layout.byte_gap(index)).max();

            assert!(
                layout.gaps.between_groups >= widest.unwrap(),
                "at {} columns: {:?}",
                columns,
                layout.gaps
            );
            // And the halves of the line never close up either
            assert!(layout.gaps.before_ascii >= TIGHT.before_ascii);
        }
    }

    #[test]
    fn test_wide_lines_stretch_inside_their_groups_too() {
        // A budget per group rather than a width per gap, because raising
        // every gap of a 48-byte line at once costs 42 columns and a line
        // never has that much spare: the bytes would sit tight at every
        // width and the whole margin would collect in one place
        for pairs in 1..8 {
            let bytes = pairs * 2 * GROUP;
            // The last width before another pair of groups fits
            let columns = tight(bytes + 2 * GROUP).columns(8) - 1;

            let stretched = LineLayout::fitting(columns, 1024);
            assert_eq!(stretched.bytes(), bytes);
            assert!(
                stretched.gaps.between_bytes > TIGHT.between_bytes,
                "{} bytes a line never loosen: {:?}",
                bytes,
                stretched.gaps
            );
        }
    }

    #[test]
    fn test_no_gap_hoards_the_width_the_others_round_off() {
        // Rounding has to land somewhere, and the gutter before the ASCII
        // half is where it does the least harm — but a gutter several groups
        // wide would just be the margin this view set out to remove
        for columns in 78..1200 {
            let layout = LineLayout::fitting(columns, 1024);
            assert!(
                layout.gaps.before_ascii <= 2 * layout.groups() + layout.gaps.between_groups,
                "at {} columns: {:?}",
                columns,
                layout.gaps
            );
        }
    }

    #[test]
    fn test_only_even_numbers_of_groups_are_used() {
        // A dump is read off the halves of a line; three groups have no
        // middle to count from
        for columns in 0..800 {
            let groups = LineLayout::fitting(columns, 1024).groups();
            assert_eq!(groups % 2, 0, "{} columns gave {} groups", columns, groups);
            assert!(groups >= 2);
        }
    }

    #[test]
    fn test_wider_windows_fit_more_groups() {
        // The classic layout needs 78 columns; each further pair of groups
        // needs 66 more
        assert_eq!(LineLayout::fitting(78, 1024), LineLayout::CLASSIC);
        assert_eq!(LineLayout::fitting(143, 1024).bytes(), 2 * GROUP);
        assert_eq!(LineLayout::fitting(144, 1024), WIDE);
        assert_eq!(LineLayout::fitting(1000, 1024).bytes(), 28 * GROUP);
    }
}

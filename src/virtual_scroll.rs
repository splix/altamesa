//! Scroll geometry for lists far too long to lay out row by row.
//!
//! Iced layout runs on f32, which keeps sub-pixel precision only up to 2^23
//! (~8.4M px, ~350k table rows); beyond that scroll offsets quantize and
//! wheel steps stop registering. Longer lists therefore compress their scroll
//! strip to that height and map scrollbar position to rows proportionally,
//! computed in f64 which stays exact for any realistic row count.
//!
//! The cost of compression is precision: past the threshold one strip pixel
//! covers several rows, so the scrollbar lands near a row rather than on it.
//! That is the trade every viewer of unbounded data makes — the alternative
//! is a strip that stops responding entirely.

/// Longest scroll strip f32 can still address pixel by pixel.
const MAX_VIRTUAL_HEIGHT: f64 = 8_388_608.0;

/// The scroll strip for a list of equal-height rows.
#[derive(Debug, Clone, Copy)]
pub struct VirtualScroll {
    row_height: f32,
    rows: usize,
}

impl VirtualScroll {
    pub fn new(row_height: f32, rows: usize) -> Self {
        Self { row_height, rows }
    }

    /// Real content pixels per strip pixel; 1.0 for lists that fit.
    fn compression(&self) -> f64 {
        let content_height = self.rows as f64 * self.row_height as f64;
        (content_height / MAX_VIRTUAL_HEIGHT).max(1.0)
    }

    /// Height of the whole strip.
    pub fn height(&self) -> f32 {
        (self.rows as f64 * self.row_height as f64 / self.compression()) as f32
    }

    /// Strip position of a row's top edge.
    pub fn offset_of(&self, row: usize) -> f32 {
        (row as f64 * self.row_height as f64 / self.compression()) as f32
    }

    /// The row a strip position lands on.
    pub fn row_at(&self, y: f64) -> usize {
        (y * self.compression() / self.row_height as f64).floor() as usize
    }

    /// Strip left below a block of `count` rows rendered from `row`.
    ///
    /// Rendered rows are laid out at their real height while the strip around
    /// them is compressed, so the space after them is measured from where the
    /// block ends *on the strip* — subtracting their real height from the
    /// strip's would leave too little room and push the last rows of a long
    /// list out of reach.
    pub fn space_after(&self, row: usize, count: usize) -> f32 {
        self.height() - self.offset_of(row.saturating_add(count).min(self.rows))
    }

    /// Height a list needs to hold `count` rows rendered from `row`: the
    /// strip above and below them, and the rows themselves at full height.
    pub fn content_height(&self, row: usize, count: usize) -> f32 {
        self.offset_of(row) + count as f32 * self.row_height + self.space_after(row, count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROW: f32 = 24.0;

    #[test]
    fn test_short_list_maps_one_to_one() {
        // Below the compression threshold the math must match plain
        // row-times-height pixels exactly
        let scroll = VirtualScroll::new(ROW, 1_000);
        assert_eq!(scroll.compression(), 1.0);
        assert_eq!(scroll.height(), 24_000.0);
        assert_eq!(scroll.offset_of(500), 12_000.0);
        assert_eq!(scroll.row_at(12_000.0), 500);
    }

    #[test]
    fn test_long_list_compresses() {
        let scroll = VirtualScroll::new(ROW, 100_000_000);
        assert!(scroll.compression() > 1.0);
        assert!(scroll.height() <= MAX_VIRTUAL_HEIGHT as f32);
    }

    #[test]
    fn test_long_list_round_trip() {
        let rows = 100_000_000;
        let scroll = VirtualScroll::new(ROW, rows);
        // One strip pixel covers this many rows; mapping cannot be more
        // precise than that
        let rows_per_pixel = (scroll.compression() / ROW as f64).ceil() as usize;

        for row in [0usize, 1_000, 16_777_216, 50_000_000, rows - 1] {
            let back = scroll.row_at(scroll.offset_of(row) as f64);
            assert!(
                back.abs_diff(row) <= rows_per_pixel,
                "row {} mapped to {} (allowed error {})",
                row,
                back,
                rows_per_pixel
            );
        }
    }

    #[test]
    fn test_bottom_of_strip_reaches_the_last_row() {
        let rows = 100_000_000;
        let scroll = VirtualScroll::new(ROW, rows);
        assert!(scroll.row_at(scroll.height() as f64) >= rows - 1);
    }

    #[test]
    fn test_rendered_rows_always_fit_the_content_height() {
        // Compressed strips are the case that bites: subtracting the block's
        // real height from the strip's leaves too little room, and the last
        // rows end up outside the scrollable
        for rows in [100usize, 500_000, 100_000_000] {
            let scroll = VirtualScroll::new(ROW, rows);
            let rendered = 30;
            for first in [0, rows / 2, rows - rendered] {
                let content = scroll.content_height(first, rendered);
                let laid_out =
                    scroll.offset_of(first) + rendered as f32 * ROW + scroll.space_after(first, rendered);
                assert!(
                    content >= laid_out - f32::EPSILON,
                    "{} rows at {}: content {} < laid out {}",
                    rows,
                    first,
                    content,
                    laid_out
                );
            }
        }
    }

    #[test]
    fn test_space_after_the_last_row_is_nothing() {
        let scroll = VirtualScroll::new(ROW, 1_000);
        assert_eq!(scroll.space_after(990, 10), 0.0);
        // Overshooting the end asks for no more strip than exists
        assert_eq!(scroll.space_after(990, 999), 0.0);
    }

    #[test]
    fn test_content_height_covers_the_whole_strip() {
        // Whatever is rendered, the strip keeps its full length, so the
        // scrollbar still represents the whole list
        let scroll = VirtualScroll::new(ROW, 100_000_000);
        assert!(scroll.content_height(0, 30) >= scroll.height());
        assert!(scroll.content_height(99_999_970, 30) >= scroll.height());
    }

    #[test]
    fn test_a_gigabyte_of_dump_lines_stays_addressable() {
        // 1 GiB of blob is ~67M dump lines — past the point where a strip
        // can be laid out pixel by pixel
        let lines = 1024 * 1024 * 1024 / 16;
        let scroll = VirtualScroll::new(17.0, lines);
        assert!(scroll.height() <= MAX_VIRTUAL_HEIGHT as f32);
        assert!(scroll.row_at(scroll.height() as f64) >= lines - 1);
    }
}

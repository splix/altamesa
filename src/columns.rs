use crate::cell::Row;

pub const MIN_COLUMN_WIDTH: f32 = 80.0;
pub const MAX_COLUMN_WIDTH: f32 = 500.0;

/// How many rows data sources load at open to feed [`Columns::estimate`].
pub const SAMPLE_ROWS: usize = 100;

/// Approximate pixel width per character. Widths are estimated from text
/// length rather than measured, so opening a file needs no font metrics.
const CHAR_WIDTH: f32 = 8.0;
const CELL_PADDING: f32 = 16.0;

/// Narrowest a character gets at the table's text size: an 'i', a dot or a
/// space in the default face. Deliberately under the truth, since the only
/// use of it is a bound that must never cut a value the column had room for.
const NARROWEST_CHAR_WIDTH: f32 = 3.0;

/// Characters a cell can possibly show: the widest a column is allowed to
/// be, at the narrowest a character gets. Everything past this is clipped,
/// so rendering or measuring it is work nobody sees.
pub const MAX_CELL_CHARS: usize = (MAX_COLUMN_WIDTH / NARROWEST_CHAR_WIDTH) as usize;

/// Manages column widths for table display.
/// Supports proportional resizing while respecting min/max bounds.
/// Columns can be "fixed" by user interaction, exempting them from auto-resize.
#[derive(Debug, Clone)]
pub struct Columns {
    /// Original widths calculated from content, used as proportional base
    base_widths: Vec<f32>,
    /// Current display widths (may be scaled from base)
    widths: Vec<f32>,
    /// Tracks which columns have user-set fixed widths
    fixed: Vec<bool>,
}

impl Columns {
    /// Creates a new Columns instance with the given initial widths.
    /// These widths serve as both the initial display widths and the proportional base.
    pub fn new(widths: Vec<f32>) -> Self {
        let len = widths.len();
        Self {
            base_widths: widths.clone(),
            widths,
            fixed: vec![false; len],
        }
    }

    /// Estimate column widths from headers and a sample of rows, so files
    /// open at a reasonable layout without scanning all content.
    pub fn estimate(headers: &[String], sample: &[Row]) -> Self {
        // Measure display columns, not bytes or chars: multi-byte text
        // (Cyrillic) must not inflate the estimate, while double-width
        // glyphs (CJK) need twice the room
        use unicode_width::UnicodeWidthStr;
        let mut max_chars: Vec<usize> = headers.iter().map(|h| h.width()).collect();
        for row in sample {
            for (i, cell) in row.iter().enumerate() {
                if i < max_chars.len() {
                    max_chars[i] = max_chars[i].max(cell.cell_text(MAX_CELL_CHARS).width());
                }
            }
        }

        let widths = max_chars
            .iter()
            .map(|&chars| {
                ((chars as f32 * CHAR_WIDTH) + CELL_PADDING).clamp(MIN_COLUMN_WIDTH, MAX_COLUMN_WIDTH)
            })
            .collect();

        Self::new(widths)
    }

    /// Returns the current column widths.
    pub fn widths(&self) -> &[f32] {
        &self.widths
    }

    /// Returns the number of columns.
    pub fn len(&self) -> usize {
        self.widths.len()
    }

    /// Returns true if there are no columns.
    pub fn is_empty(&self) -> bool {
        self.widths.is_empty()
    }

    /// Sets a column's width manually and marks it as fixed.
    /// Fixed columns don't participate in proportional resizing.
    pub fn set_width(&mut self, index: usize, width: f32) {
        if index < self.widths.len() {
            self.widths[index] = width.clamp(MIN_COLUMN_WIDTH, MAX_COLUMN_WIDTH);
            self.fixed[index] = true;
        }
    }

    /// Returns whether a column has a fixed (user-set) width.
    pub fn is_fixed(&self, index: usize) -> bool {
        self.fixed.get(index).copied().unwrap_or(false)
    }

    /// Resize columns proportionally to fill the available width.
    /// Fixed columns keep their widths; remaining space is distributed among non-fixed columns.
    pub fn resize(&mut self, available_width: f32) {
        if self.base_widths.is_empty() {
            return;
        }

        let num_columns = self.base_widths.len();

        // Calculate space taken by fixed columns
        let fixed_width: f32 = self
            .widths
            .iter()
            .enumerate()
            .filter(|(i, _)| self.fixed[*i])
            .map(|(_, w)| w)
            .sum();

        // Remaining width for non-fixed columns
        let remaining_available = (available_width - fixed_width).max(0.0);

        // Base total for non-fixed columns only
        let non_fixed_base: f32 = self
            .base_widths
            .iter()
            .enumerate()
            .filter(|(i, _)| !self.fixed[*i])
            .map(|(_, w)| w)
            .sum();

        if non_fixed_base == 0.0 {
            return;
        }

        let mut new_widths = self.widths.clone();
        let mut locked = self.fixed.clone();

        // Iteratively distribute space, locking columns that hit bounds
        let mut remaining_width = remaining_available;
        let mut remaining_base = non_fixed_base;

        loop {
            let mut any_locked = false;

            for i in 0..num_columns {
                if locked[i] {
                    continue;
                }

                let proportion = self.base_widths[i] / remaining_base;
                let target = remaining_width * proportion;

                if target < MIN_COLUMN_WIDTH {
                    new_widths[i] = MIN_COLUMN_WIDTH;
                    locked[i] = true;
                    remaining_width -= MIN_COLUMN_WIDTH;
                    remaining_base -= self.base_widths[i];
                    any_locked = true;
                } else if target > MAX_COLUMN_WIDTH {
                    new_widths[i] = MAX_COLUMN_WIDTH;
                    locked[i] = true;
                    remaining_width -= MAX_COLUMN_WIDTH;
                    remaining_base -= self.base_widths[i];
                    any_locked = true;
                }
            }

            if !any_locked || remaining_base <= 0.0 {
                break;
            }
        }

        // Distribute remaining space among unlocked columns
        for i in 0..num_columns {
            if !locked[i] {
                let proportion = self.base_widths[i] / remaining_base;
                new_widths[i] =
                    (remaining_width * proportion).clamp(MIN_COLUMN_WIDTH, MAX_COLUMN_WIDTH);
            }
        }

        self.widths = new_widths;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::cell::CellValue;

    fn text_row(cells: &[&str]) -> Row {
        cells.iter().map(|&c| CellValue::from(c)).collect()
    }

    #[test]
    fn test_estimate_measures_only_what_a_column_could_show() {
        // A column stops at MAX_COLUMN_WIDTH however long the value is, so
        // measuring the whole of a megabyte-long cell — a hundred rows of
        // them, at open — buys nothing
        let sample = vec![text_row(&["x".repeat(1_000_000).as_str()])];
        let columns = Columns::estimate(&["h".to_string()], &sample);

        assert_eq!(columns.widths(), &[MAX_COLUMN_WIDTH]);
    }

    #[test]
    fn test_estimate_uses_longest_content() {
        let headers = vec!["short".to_string(), "long".to_string()];
        let sample = vec![text_row(&["x", &"a".repeat(50)])];

        let columns = Columns::estimate(&headers, &sample);

        assert!(columns.widths()[1] > columns.widths()[0]);
    }

    #[test]
    fn test_estimate_respects_bounds() {
        let headers = vec!["a".to_string(), "b".to_string()];
        let sample = vec![text_row(&["1", &"x".repeat(200)])];

        let columns = Columns::estimate(&headers, &sample);

        assert_eq!(columns.widths()[0], MIN_COLUMN_WIDTH);
        assert_eq!(columns.widths()[1], MAX_COLUMN_WIDTH);
    }

    #[test]
    fn test_estimate_counts_display_width() {
        // 5 CJK glyphs render as 10 columns — same as 10 ASCII chars —
        // while their UTF-8 byte count (15) must not matter
        let headers = vec!["a".to_string(), "b".to_string()];
        let sample = vec![text_row(&["漢字漢字漢", "abcdefghij"])];

        let columns = Columns::estimate(&headers, &sample);

        assert_eq!(columns.widths()[0], columns.widths()[1]);
    }

    #[test]
    fn test_estimate_without_sample_uses_headers() {
        let headers = vec!["a_rather_long_header_name".to_string()];

        let columns = Columns::estimate(&headers, &[]);

        assert!(columns.widths()[0] > MIN_COLUMN_WIDTH);
    }

    #[test]
    fn test_new_columns() {
        let widths = vec![100.0, 150.0, 200.0];
        let columns = Columns::new(widths.clone());

        assert_eq!(columns.widths(), &widths);
        assert_eq!(columns.len(), 3);
        assert!(!columns.is_empty());
    }

    #[test]
    fn test_empty_columns() {
        let columns = Columns::new(vec![]);

        assert!(columns.is_empty());
        assert_eq!(columns.len(), 0);
    }

    #[test]
    fn test_resize_proportional() {
        let columns = Columns::new(vec![100.0, 200.0]);
        let original_ratio = columns.widths()[0] / columns.widths()[1];

        let mut columns = columns;
        columns.resize(600.0);

        let new_ratio = columns.widths()[0] / columns.widths()[1];

        // Proportions should be preserved
        assert!((original_ratio - new_ratio).abs() < 0.01);

        // Total should approximately match available width
        let total: f32 = columns.widths().iter().sum();
        assert!((total - 600.0).abs() < 1.0);
    }

    #[test]
    fn test_resize_respects_minimum() {
        let mut columns = Columns::new(vec![100.0, 100.0, 100.0]);

        // Try to resize to very small width
        columns.resize(100.0);

        // All columns should be at minimum width
        for width in columns.widths() {
            assert!(*width >= MIN_COLUMN_WIDTH);
        }
    }

    #[test]
    fn test_resize_respects_maximum() {
        let mut columns = Columns::new(vec![100.0, 100.0]);

        // Resize to very large width
        columns.resize(5000.0);

        // All columns should be at maximum width
        for width in columns.widths() {
            assert!(*width <= MAX_COLUMN_WIDTH);
        }
    }

    #[test]
    fn test_resize_mixed_clamping() {
        // One small base, one large base
        let mut columns = Columns::new(vec![50.0, 200.0]);

        // Resize to a width where the smaller column hits minimum
        columns.resize(200.0);

        // First column should hit minimum
        assert_eq!(columns.widths()[0], MIN_COLUMN_WIDTH);
        // Second column gets the remaining space
        assert!(columns.widths()[1] > MIN_COLUMN_WIDTH);
    }

    #[test]
    fn test_resize_empty_columns() {
        let mut columns = Columns::new(vec![]);

        // Should not panic
        columns.resize(500.0);
        assert!(columns.is_empty());
    }

    #[test]
    fn test_resize_preserves_proportions_with_three_columns() {
        let mut columns = Columns::new(vec![100.0, 200.0, 300.0]);

        // Use 900 total so columns stay within bounds (150, 300, 450)
        columns.resize(900.0);

        let widths = columns.widths();
        // Check proportions: 1:2:3
        let ratio_1_2 = widths[0] / widths[1];
        let ratio_2_3 = widths[1] / widths[2];

        assert!((ratio_1_2 - 0.5).abs() < 0.01);
        assert!((ratio_2_3 - (2.0 / 3.0)).abs() < 0.01);
    }

    #[test]
    fn test_multiple_resizes() {
        let mut columns = Columns::new(vec![100.0, 200.0]);

        // Resize multiple times
        columns.resize(600.0);
        columns.resize(300.0);
        columns.resize(450.0);

        // Proportions should still be maintained (1:2)
        let ratio = columns.widths()[0] / columns.widths()[1];
        assert!((ratio - 0.5).abs() < 0.01);
    }

    #[test]
    fn test_set_width_marks_as_fixed() {
        let mut columns = Columns::new(vec![100.0, 200.0]);

        assert!(!columns.is_fixed(0));
        assert!(!columns.is_fixed(1));

        columns.set_width(0, 150.0);

        assert!(columns.is_fixed(0));
        assert!(!columns.is_fixed(1));
        assert_eq!(columns.widths()[0], 150.0);
    }

    #[test]
    fn test_set_width_clamps_to_bounds() {
        let mut columns = Columns::new(vec![100.0, 200.0]);

        // Below minimum
        columns.set_width(0, 50.0);
        assert_eq!(columns.widths()[0], MIN_COLUMN_WIDTH);

        // Above maximum
        columns.set_width(1, 1000.0);
        assert_eq!(columns.widths()[1], MAX_COLUMN_WIDTH);
    }

    #[test]
    fn test_fixed_columns_not_resized() {
        let mut columns = Columns::new(vec![100.0, 100.0, 100.0]);

        // Fix the middle column
        columns.set_width(1, 200.0);

        // Resize - fixed column should stay at 200
        columns.resize(500.0);

        assert_eq!(columns.widths()[1], 200.0);
        // Other columns should share the remaining 300
        let other_total = columns.widths()[0] + columns.widths()[2];
        assert!((other_total - 300.0).abs() < 1.0);
    }

    #[test]
    fn test_resize_with_all_fixed() {
        let mut columns = Columns::new(vec![100.0, 200.0]);

        columns.set_width(0, 150.0);
        columns.set_width(1, 250.0);

        // Resize should have no effect
        columns.resize(1000.0);

        assert_eq!(columns.widths()[0], 150.0);
        assert_eq!(columns.widths()[1], 250.0);
    }
}

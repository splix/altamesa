const MIN_COLUMN_WIDTH: f32 = 80.0;
const MAX_COLUMN_WIDTH: f32 = 500.0;

/// Manages column widths for table display.
/// Supports proportional resizing while respecting min/max bounds.
#[derive(Debug, Clone)]
pub struct Columns {
    /// Original widths calculated from content, used as proportional base
    base_widths: Vec<f32>,
    /// Current display widths (may be scaled from base)
    widths: Vec<f32>,
}

impl Columns {
    /// Creates a new Columns instance with the given initial widths.
    /// These widths serve as both the initial display widths and the proportional base.
    pub fn new(widths: Vec<f32>) -> Self {
        Self {
            base_widths: widths.clone(),
            widths,
        }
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

    /// Resize columns proportionally to fill the available width.
    /// Columns maintain their relative proportions while respecting min/max bounds.
    pub fn resize(&mut self, available_width: f32) {
        if self.base_widths.is_empty() {
            return;
        }

        let base_total: f32 = self.base_widths.iter().sum();
        if base_total == 0.0 {
            return;
        }

        let num_columns = self.base_widths.len();
        let mut new_widths = vec![0.0f32; num_columns];
        let mut locked = vec![false; num_columns];

        // Iteratively distribute space, locking columns that hit bounds
        let mut remaining_width = available_width;
        let mut remaining_base: f32 = base_total;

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
}

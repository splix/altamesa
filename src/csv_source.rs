use crate::columns::Columns;
use crate::data_source::DataSource;
use crate::data_view::DataView;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

const SAMPLE_ROWS: usize = 100;
const MIN_COLUMN_WIDTH: f32 = 80.0;
const MAX_COLUMN_WIDTH: f32 = 500.0;
const CHAR_WIDTH: f32 = 8.0; // Approximate width per character
const LOAD_BATCH_SIZE: usize = 1000;

pub struct CsvDataSource {
    headers: Vec<String>,
    columns: Columns,
    rows: Vec<Vec<String>>,
    reader: Option<csv::Reader<BufReader<File>>>,
    eof_reached: bool,
}

impl CsvDataSource {
    pub fn new(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let file = File::open(path)?;
        let mut reader = csv::ReaderBuilder::new()
            .has_headers(true)
            .from_reader(BufReader::new(file));

        let headers: Vec<String> = reader
            .headers()?
            .iter()
            .map(|h| h.to_string())
            .collect();

        let num_columns = headers.len();
        let mut max_widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();

        // Sample rows to estimate column widths
        let mut rows = Vec::new();
        let mut eof_reached = false;

        for _ in 0..SAMPLE_ROWS {
            match reader.records().next() {
                Some(Ok(record)) => {
                    let row: Vec<String> = record.iter().map(|f| f.to_string()).collect();
                    for (i, field) in row.iter().enumerate() {
                        if i < max_widths.len() {
                            max_widths[i] = max_widths[i].max(field.len());
                        }
                    }
                    rows.push(row);
                }
                Some(Err(e)) => return Err(Box::new(e)),
                None => {
                    eof_reached = true;
                    break;
                }
            }
        }

        let column_widths: Vec<f32> = max_widths
            .iter()
            .map(|&w| {
                let width = (w as f32 * CHAR_WIDTH) + 16.0;
                width.clamp(MIN_COLUMN_WIDTH, MAX_COLUMN_WIDTH)
            })
            .collect();

        let column_widths = if column_widths.len() < num_columns {
            let mut widths = column_widths;
            widths.resize(num_columns, MIN_COLUMN_WIDTH);
            widths
        } else {
            column_widths
        };

        Ok(Self {
            headers,
            columns: Columns::new(column_widths),
            rows,
            reader: if eof_reached { None } else { Some(reader) },
            eof_reached,
        })
    }
}

impl DataSource for CsvDataSource {
    fn headers(&self) -> &[String] {
        &self.headers
    }

    fn get_row(&self, index: usize) -> Option<&Vec<String>> {
        self.rows.get(index)
    }

    fn known_row_count(&self) -> usize {
        self.rows.len()
    }

    fn is_eof(&self) -> bool {
        self.eof_reached
    }

    fn ensure_rows_loaded(&mut self, _from: usize, up_to: usize) -> bool {
        if self.eof_reached || up_to <= self.rows.len() {
            return false;
        }

        let reader = match self.reader.as_mut() {
            Some(r) => r,
            None => return false,
        };

        let rows_to_load = (up_to - self.rows.len()).max(LOAD_BATCH_SIZE);
        let mut loaded = false;

        for _ in 0..rows_to_load {
            match reader.records().next() {
                Some(Ok(record)) => {
                    let row: Vec<String> = record.iter().map(|f| f.to_string()).collect();
                    self.rows.push(row);
                    loaded = true;
                }
                Some(Err(_)) => {
                    continue;
                }
                None => {
                    self.eof_reached = true;
                    self.reader = None;
                    break;
                }
            }
        }

        loaded
    }
}

impl DataView for CsvDataSource {
    fn columns(&self) -> &Columns {
        &self.columns
    }

    fn columns_mut(&mut self) -> &mut Columns {
        &mut self.columns
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn create_test_csv(content: &str) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        file.flush().unwrap();
        file
    }

    #[test]
    fn test_headers_extracted() {
        let csv = create_test_csv("name,age,city\nAlice,30,NYC\n");
        let source = CsvDataSource::new(csv.path()).unwrap();

        assert_eq!(source.headers(), &["name", "age", "city"]);
    }

    #[test]
    fn test_rows_loaded_on_creation() {
        let csv = create_test_csv("a,b\n1,2\n3,4\n5,6\n");
        let source = CsvDataSource::new(csv.path()).unwrap();

        assert_eq!(source.known_row_count(), 3);
        assert_eq!(source.get_row(0), Some(&vec!["1".to_string(), "2".to_string()]));
        assert_eq!(source.get_row(2), Some(&vec!["5".to_string(), "6".to_string()]));
    }

    #[test]
    fn test_eof_detected_for_small_file() {
        let csv = create_test_csv("x\n1\n2\n");
        let source = CsvDataSource::new(csv.path()).unwrap();

        assert!(source.is_eof());
    }

    #[test]
    fn test_eof_not_reached_for_large_file() {
        let mut content = String::from("value\n");
        for i in 0..150 {
            content.push_str(&format!("{}\n", i));
        }
        let csv = create_test_csv(&content);
        let source = CsvDataSource::new(csv.path()).unwrap();

        // Only first 100 rows loaded initially
        assert_eq!(source.known_row_count(), SAMPLE_ROWS);
        assert!(!source.is_eof());
    }

    #[test]
    fn test_progressive_loading() {
        let mut content = String::from("n\n");
        for i in 0..200 {
            content.push_str(&format!("{}\n", i));
        }
        let csv = create_test_csv(&content);
        let mut source = CsvDataSource::new(csv.path()).unwrap();

        assert_eq!(source.known_row_count(), SAMPLE_ROWS);
        assert!(!source.is_eof());

        // Request more rows
        let loaded = source.ensure_rows_loaded(0, 150);
        assert!(loaded);
        assert!(source.known_row_count() >= 150);

        // Load all remaining
        source.ensure_rows_loaded(0, 1000);
        assert_eq!(source.known_row_count(), 200);
        assert!(source.is_eof());
    }

    #[test]
    fn test_get_row_out_of_bounds() {
        let csv = create_test_csv("h\n1\n2\n");
        let source = CsvDataSource::new(csv.path()).unwrap();

        assert!(source.get_row(0).is_some());
        assert!(source.get_row(1).is_some());
        assert!(source.get_row(2).is_none());
        assert!(source.get_row(100).is_none());
    }

    #[test]
    fn test_column_widths_minimum() {
        let csv = create_test_csv("a,b\n1,2\n");
        let source = CsvDataSource::new(csv.path()).unwrap();

        // Short columns should use minimum width
        for width in source.columns().widths() {
            assert!(*width >= MIN_COLUMN_WIDTH);
        }
    }

    #[test]
    fn test_column_widths_based_on_content() {
        let long_value = "a".repeat(50);
        let csv = create_test_csv(&format!("short,long\nx,{}\n", long_value));
        let source = CsvDataSource::new(csv.path()).unwrap();

        let widths = source.columns().widths();
        // Second column should be wider due to long content
        assert!(widths[1] > widths[0]);
    }

    #[test]
    fn test_column_widths_maximum() {
        let very_long = "x".repeat(200);
        let csv = create_test_csv(&format!("col\n{}\n", very_long));
        let source = CsvDataSource::new(csv.path()).unwrap();

        // Should be capped at maximum
        assert!(source.columns().widths()[0] <= MAX_COLUMN_WIDTH);
    }

    #[test]
    fn test_empty_csv_only_headers() {
        let csv = create_test_csv("a,b,c\n");
        let source = CsvDataSource::new(csv.path()).unwrap();

        assert_eq!(source.headers().len(), 3);
        assert_eq!(source.known_row_count(), 0);
        assert!(source.is_eof());
    }

    #[test]
    fn test_ensure_rows_loaded_returns_false_when_already_loaded() {
        let csv = create_test_csv("h\n1\n2\n3\n");
        let mut source = CsvDataSource::new(csv.path()).unwrap();

        // Already at EOF
        assert!(source.is_eof());

        // Should return false - nothing to load
        let loaded = source.ensure_rows_loaded(0, 10);
        assert!(!loaded);
    }

    #[test]
    fn test_file_not_found() {
        let result = CsvDataSource::new(Path::new("/nonexistent/path.csv"));
        assert!(result.is_err());
    }

    #[test]
    fn test_columns_integration() {
        // Test that CsvDataSource properly integrates with Columns
        let csv = create_test_csv("short,much_longer_header\nx,y\n");
        let mut source = CsvDataSource::new(csv.path()).unwrap();

        let original_widths = source.columns().widths().to_vec();
        assert_eq!(original_widths.len(), 2);

        // Resize through the DataView interface
        source.columns_mut().resize(600.0);

        let new_widths = source.columns().widths();
        assert_eq!(new_widths.len(), 2);

        // Total should approximately match available width
        let total: f32 = new_widths.iter().sum();
        assert!((total - 600.0).abs() < 1.0);
    }
}

use crate::cell::{CellValue, Row};
use crate::columns::SAMPLE_ROWS;
use crate::data_source::DataSource;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

const LOAD_BATCH_SIZE: usize = 1000;

pub struct CsvDataSource {
    headers: Vec<String>,
    rows: Vec<Row>,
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

        // Sample rows to estimate column widths
        let mut rows = Vec::new();
        let mut eof_reached = false;

        for _ in 0..SAMPLE_ROWS {
            match reader.records().next() {
                Some(Ok(record)) => {
                    rows.push(record.iter().map(CellValue::from).collect());
                }
                Some(Err(e)) => return Err(Box::new(e)),
                None => {
                    eof_reached = true;
                    break;
                }
            }
        }

        Ok(Self {
            headers,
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

    fn get_row(&self, index: usize) -> Option<&Row> {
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
                    let row: Row = record.iter().map(CellValue::from).collect();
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
        assert_eq!(source.get_row(0), Some(&vec!["1".into(), "2".into()]));
        assert_eq!(source.get_row(2), Some(&vec!["5".into(), "6".into()]));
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

}

use crate::cell::{error_row, CellValue, Row};
use crate::columns::SAMPLE_ROWS;
use crate::data_source::DataSource;
use crate::row_cache::{RowCache, READ_AHEAD_ROWS};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

/// Maximum rows to keep in the sliding cache, as for the other sources: a
/// CSV can be larger than memory, and holding every row it ever showed is
/// how a viewer of a 20 GB file gets killed halfway through it.
const MAX_CACHE_ROWS: usize = 50_000;

/// Rows loaded before the requested window whenever the reader has to seek.
///
/// Going back costs a pass over everything before the target, so a window
/// that started exactly at the first row asked for would pay that pass again
/// on the very next step upward — once per scroll, for as long as the user
/// keeps scrolling up.
const READ_BEHIND_ROWS: usize = 5_000;

/// Data source for a delimited text file.
///
/// A CSV reader is a one-way cursor over an unindexed file: it can say what
/// comes next and nothing else. Rows behind the cursor are reachable only by
/// opening the file again and counting from the top, which is what scrolling
/// back past the cache does here.
pub struct CsvDataSource {
    /// Kept for exactly those re-reads.
    path: PathBuf,
    headers: Vec<String>,
    cache: RowCache,
    /// The open cursor; None once it has run out of file.
    reader: Option<csv::Reader<BufReader<File>>>,
    /// Global index of the row the cursor will yield next, which is also
    /// where the cache ends.
    reader_position: usize,
    /// Rows seen so far. Final once [`Self::eof_reached`] is set, and never
    /// falls back when a re-read starts over from the top.
    discovered_rows: usize,
    /// Whether the file has been read to its end at least once, which is
    /// when the row count stops being a lower bound.
    eof_reached: bool,
}

/// A cursor on the first record of the file.
fn open(path: &Path) -> Result<csv::Reader<BufReader<File>>, csv::Error> {
    let file = File::open(path)?;
    Ok(csv::ReaderBuilder::new()
        .has_headers(true)
        .from_reader(BufReader::new(file)))
}

impl CsvDataSource {
    pub fn new(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let mut reader = open(path)?;
        let headers: Vec<String> = reader.headers()?.iter().map(|h| h.to_string()).collect();

        let mut source = Self {
            path: path.to_path_buf(),
            headers,
            cache: RowCache::new(),
            reader: Some(reader),
            reader_position: 0,
            discovered_rows: 0,
            eof_reached: false,
        };
        // Every source preloads a sample at open; it doubles as the content
        // column widths are estimated from
        source.read_forward(SAMPLE_ROWS);

        Ok(source)
    }

    /// Read up to `count` rows forward from the cursor into the cache.
    fn read_forward(&mut self, count: usize) -> bool {
        let Some(reader) = self.reader.as_mut() else {
            return false;
        };
        let mut loaded = false;

        for _ in 0..count {
            match reader.records().next() {
                Some(Ok(record)) => {
                    self.cache
                        .push(record.iter().map(CellValue::from).collect());
                }
                // A record that will not parse still occupies its line, so it
                // takes up a row here too: dropping it would shift every row
                // below it and make row numbers disagree with the file
                Some(Err(e)) => {
                    tracing::warn!(%e, position = self.reader_position, "undecodable csv record, showing an error row");
                    self.cache.push(error_row(self.headers.len()));
                }
                None => {
                    self.eof_reached = true;
                    self.reader = None;
                    break;
                }
            }
            self.reader_position += 1;
            self.discovered_rows = self.discovered_rows.max(self.reader_position);
            loaded = true;
        }

        loaded
    }

    /// Where to put the cursor to serve a window starting at `row`.
    ///
    /// Reaching back costs nothing when the cursor has to go back anyway —
    /// that pass over the file is already being paid, and starting it a
    /// little earlier spares the next step upward the same trip. Reaching
    /// back past the cursor on a *forward* jump would turn a short skip into
    /// that whole pass, so the cursor is where the reach stops.
    fn seek_target(&self, row: usize) -> usize {
        let behind = row.saturating_sub(READ_BEHIND_ROWS);
        if row < self.reader_position {
            behind
        } else {
            behind.max(self.reader_position)
        }
    }

    /// Put the cursor on `row` and start a fresh window there.
    ///
    /// Going back means opening the file again and reading past everything
    /// before `row` — the price of a format with no index, paid only when
    /// the user scrolls behind what the cache still holds.
    fn seek_to(&mut self, row: usize) {
        if row < self.reader_position {
            match open(&self.path) {
                Ok(reader) => {
                    self.reader = Some(reader);
                    self.reader_position = 0;
                }
                // Leaves the cache where it is: showing the rows already read
                // beats emptying the table because the file moved
                Err(e) => {
                    tracing::warn!(%e, "cannot reopen the csv file to scroll back");
                    return;
                }
            }
        }

        self.skip_to(row);
        self.cache.replace(self.reader_position, Vec::new());
    }

    /// Read and drop rows until the cursor reaches `row`.
    fn skip_to(&mut self, row: usize) {
        let Some(reader) = self.reader.as_mut() else {
            return;
        };
        while self.reader_position < row {
            match reader.records().next() {
                Some(_) => self.reader_position += 1,
                None => {
                    self.eof_reached = true;
                    self.reader = None;
                    break;
                }
            }
        }
        self.discovered_rows = self.discovered_rows.max(self.reader_position);
    }
}

impl DataSource for CsvDataSource {
    fn headers(&self) -> &[String] {
        &self.headers
    }

    fn get_row(&self, index: usize) -> Option<&Row> {
        self.cache.get(index)
    }

    fn known_row_count(&self) -> usize {
        self.discovered_rows
    }

    fn is_eof(&self) -> bool {
        self.eof_reached
    }

    fn ensure_rows_loaded(&mut self, from: usize, up_to: usize) -> bool {
        // Once the end is known the total is final, so a request past it is
        // satisfied by the cached tail — callers routinely ask beyond the end
        let up_to = if self.eof_reached {
            up_to.min(self.discovered_rows)
        } else {
            up_to
        };

        if self.cache.covers(from, up_to) {
            return false;
        }

        // The cursor reads forward only, so a window that does not continue
        // the cached one has to be reached by seeking to it
        if from < self.cache.start() || from > self.reader_position {
            tracing::debug!(
                from,
                up_to,
                cache_start = self.cache.start(),
                reader_pos = self.reader_position,
                "ensure_rows_loaded: seeking"
            );
            self.seek_to(self.seek_target(from));
        }

        let count = up_to
            .saturating_sub(self.reader_position)
            .max(READ_AHEAD_ROWS);
        let loaded = self.read_forward(count);
        self.cache.evict_to_limit(MAX_CACHE_ROWS, from);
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
    fn test_a_malformed_record_keeps_its_row() {
        // A record with more fields than the header is one csv rejects
        let csv = create_test_csv("a,b\n1,2\n3,4,5\n6,7\n");
        let source = CsvDataSource::new(csv.path()).unwrap();

        assert_eq!(source.known_row_count(), 3);
        assert_eq!(source.get_row(1).unwrap()[0].to_string(), "<decode error>");
        // The row below keeps its place instead of sliding up into the gap
        assert_eq!(source.get_row(2), Some(&vec!["6".into(), "7".into()]));
    }

    #[test]
    fn test_a_malformed_record_in_the_sample_still_opens_the_file() {
        // Which records land in the opening sample is an accident of where
        // the damage is; it must not decide whether the file opens at all
        let csv = create_test_csv("a,b\n1,2,3\n4,5\n");
        let source = CsvDataSource::new(csv.path()).unwrap();

        assert_eq!(source.known_row_count(), 2);
        assert_eq!(source.get_row(1), Some(&vec!["4".into(), "5".into()]));
    }

    /// A one-column file whose every row is its own index.
    fn numbered_csv(rows: usize) -> NamedTempFile {
        let mut content = String::from("n\n");
        for i in 0..rows {
            content.push_str(&format!("{}\n", i));
        }
        create_test_csv(&content)
    }

    #[test]
    fn test_scrolling_back_past_the_window_rereads_the_file() {
        let csv = numbered_csv(20_000);
        let mut source = CsvDataSource::new(csv.path()).unwrap();

        // Jumping ahead moves the window; the rows well behind it are let go
        source.ensure_rows_loaded(15_000, 15_040);
        assert_eq!(source.get_row(15_000), Some(&vec!["15000".into()]));
        assert!(source.get_row(0).is_none());

        // Coming back opens the file again — the only way back for a cursor
        // that reads forward only
        source.ensure_rows_loaded(0, 40);
        assert_eq!(source.get_row(0), Some(&vec!["0".into()]));
        // What the pass over the file found stands, even from the top again
        assert_eq!(source.known_row_count(), 20_000);
    }

    #[test]
    fn test_a_short_forward_jump_does_not_send_the_reader_back() {
        let csv = numbered_csv(20_000);
        let mut source = CsvDataSource::new(csv.path()).unwrap();
        source.ensure_rows_loaded(0, 5_000);
        let cursor = source.reader_position;

        // Reaching back for a window just past the cursor would put the
        // cursor behind itself — and going back means reading the whole file
        // again, which is what a forward jump is trying to avoid
        source.ensure_rows_loaded(cursor + 100, cursor + 140);

        assert!(
            source.cache.start() >= cursor,
            "window started at {}, behind the cursor at {}",
            source.cache.start(),
            cursor
        );
        assert_eq!(
            source.get_row(cursor + 100),
            Some(&vec![(cursor + 100).to_string().into()])
        );
    }

    #[test]
    fn test_the_end_of_the_file_stays_known_after_a_reopen() {
        let csv = numbered_csv(20_000);
        let mut source = CsvDataSource::new(csv.path()).unwrap();

        while !source.is_eof() {
            let known = source.known_row_count();
            source.ensure_rows_loaded(known, known + 10_000);
        }
        assert_eq!(source.known_row_count(), 20_000);

        // Scrolling back opens the file again; what it was found to hold is
        // settled and does not become a lower bound once more
        source.ensure_rows_loaded(0, 40);

        assert!(source.is_eof());
        assert_eq!(source.known_row_count(), 20_000);
    }

    #[test]
    fn test_a_seek_keeps_rows_behind_the_window() {
        let csv = numbered_csv(20_000);
        let mut source = CsvDataSource::new(csv.path()).unwrap();

        source.ensure_rows_loaded(15_000, 15_040);

        // The window reaches back behind where the view landed, so the step
        // that scrolling up takes next is already in hand
        assert_eq!(source.cache.start(), 15_000 - READ_BEHIND_ROWS);
        assert!(
            !source.ensure_rows_loaded(14_960, 15_000),
            "a screen back should not send the reader over the file again"
        );
    }

    #[test]
    fn test_scanning_to_the_end_does_not_keep_the_whole_file() {
        // The End key's scan, as the app runs it: read forward until the
        // file is exhausted. Holding every row it passed is how a viewer of
        // a file larger than memory dies partway through
        let mut content = String::from("n\n");
        for i in 0..120_000 {
            content.push_str(&format!("{}\n", i));
        }
        let csv = create_test_csv(&content);
        let mut source = CsvDataSource::new(csv.path()).unwrap();

        while !source.is_eof() {
            let known = source.known_row_count();
            source.ensure_rows_loaded(known, known + 10_000);
        }

        assert_eq!(source.known_row_count(), 120_000);
        assert!(
            source.cache.len() <= MAX_CACHE_ROWS,
            "cache held {} rows",
            source.cache.len()
        );
        // The tail is what the viewport lands on, and it is still there
        assert_eq!(source.get_row(119_999), Some(&vec!["119999".into()]));
    }

    #[test]
    fn test_a_row_count_once_discovered_is_not_forgotten() {
        let mut content = String::from("n\n");
        for i in 0..150 {
            content.push_str(&format!("{}\n", i));
        }
        let csv = create_test_csv(&content);
        let mut source = CsvDataSource::new(csv.path()).unwrap();

        source.ensure_rows_loaded(0, 1000);
        assert_eq!(source.known_row_count(), 150);

        // Re-reading from the top puts the cursor back to zero; what the
        // file was found to hold does not go back with it
        source.ensure_rows_loaded(0, 10);
        assert_eq!(source.known_row_count(), 150);
    }

    #[test]
    fn test_file_not_found() {
        let result = CsvDataSource::new(Path::new("/nonexistent/path.csv"));
        assert!(result.is_err());
    }

}

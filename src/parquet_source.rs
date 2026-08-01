use crate::columns::{Columns, SAMPLE_ROWS};
use crate::data_source::{bytes_placeholder, DataSource};
use crate::data_view::DataView;
use arrow::array::{Array, ArrayRef, AsArray, RecordBatch};
use arrow::compute::cast;
use arrow::datatypes::DataType;
use arrow::error::ArrowError;
use arrow::util::display::{ArrayFormatter, FormatOptions};
use parquet::arrow::arrow_reader::{
    ArrowReaderMetadata, ParquetRecordBatchReaderBuilder, RowSelection, RowSelector,
};
use parquet::errors::ParquetError;
use std::fs::File;
use std::path::Path;
use std::time::Instant;

/// Rows decoded past the requested window so nearby forward scrolling
/// hits the cache instead of rebuilding a reader.
const READ_AHEAD_ROWS: usize = 10_000;

/// Rows decoded before the requested window. Without it, scrolling upward
/// would fall just below the cache on every step and reload per row.
const READ_BEHIND_ROWS: usize = 5_000;

/// Data source for a local Parquet file.
///
/// Unlike Avro, which reveals block positions only as they are read, the
/// Parquet footer describes the whole file upfront: exact row count, row
/// group boundaries, and schema. That makes reads stateless — every cache
/// miss builds a fresh reader over just the row groups it needs, so seeking
/// anywhere in the file costs the same.
pub struct ParquetDataSource {
    /// Kept open to derive per-window readers via `try_clone`.
    file: File,
    /// Footer metadata loaded once, so per-window readers skip re-parsing it.
    metadata: ArrowReaderMetadata,
    headers: Vec<String>,
    columns: Columns,
    /// Row counts per row group, in file order — the seek index mapping
    /// global row offsets to row groups.
    row_group_sizes: Vec<usize>,
    total_rows: usize,
    /// Global row index of the first element in `rows`.
    cache_start: usize,
    /// Sliding window of decoded rows.
    rows: Vec<Vec<String>>,
}

impl ParquetDataSource {
    pub fn new(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let file = File::open(path)?;
        let metadata = ArrowReaderMetadata::load(&file, Default::default())?;

        let headers: Vec<String> = metadata
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        let row_group_sizes: Vec<usize> = metadata
            .metadata()
            .row_groups()
            .iter()
            .map(|g| g.num_rows() as usize)
            .collect();
        let total_rows = row_group_sizes.iter().sum();

        let mut source = Self {
            file,
            metadata,
            headers,
            columns: Columns::new(Vec::new()),
            row_group_sizes,
            total_rows,
            cache_start: 0,
            rows: Vec::new(),
        };

        source.load_window(0, SAMPLE_ROWS)?;
        let columns = Columns::estimate(&source.headers, &source.rows);
        source.columns = columns;

        tracing::debug!(
            total_rows = source.total_rows,
            row_groups = source.row_group_sizes.len(),
            "ParquetDataSource::new complete"
        );

        Ok(source)
    }

    /// Decode rows `[from..up_to)` into display strings.
    ///
    /// Failing to construct the reader is an error, but a batch that fails
    /// mid-decode is not: the remaining rows are filled with an error
    /// placeholder. Dropping them instead would misalign every row below,
    /// and leaving the window short would make the cache unable to satisfy
    /// the range, re-running the failing decode on every scroll event.
    fn decode_rows(&self, from: usize, up_to: usize) -> Result<Vec<Vec<String>>, ParquetError> {
        if from >= up_to {
            return Ok(Vec::new());
        }
        let start = Instant::now();

        let file = self
            .file
            .try_clone()
            .map_err(|e| ParquetError::General(format!("failed to clone file handle: {}", e)))?;

        let (row_groups, selection) = self.plan_read(from, up_to);
        let reader = ParquetRecordBatchReaderBuilder::new_with_metadata(file, self.metadata.clone())
            .with_row_groups(row_groups)
            .with_row_selection(selection)
            .build()?;

        let expected = up_to - from;
        let mut rows = Vec::with_capacity(expected);
        for batch in reader {
            match batch.and_then(|batch| append_batch(&batch, &mut rows)) {
                Ok(()) => {}
                Err(e) => {
                    tracing::warn!(%e, from, up_to, "failed to decode parquet batch, padding window with error rows");
                    break;
                }
            }
        }
        while rows.len() < expected {
            rows.push(error_row(self.headers.len()));
        }

        tracing::debug!(
            from,
            up_to,
            rows = rows.len(),
            elapsed_ms = start.elapsed().as_millis() as u64,
            "decode_rows"
        );

        Ok(rows)
    }

    /// Decode rows `[from..up_to)` into the cache, replacing previous contents.
    fn load_window(&mut self, from: usize, up_to: usize) -> Result<bool, ParquetError> {
        let from = from.min(self.total_rows);
        let up_to = up_to.min(self.total_rows);
        if from >= up_to {
            return Ok(false);
        }

        self.rows = self.decode_rows(from, up_to)?;
        self.cache_start = from;
        Ok(true)
    }

    /// Grow the cache to `window_end`, decoding only rows past the current
    /// end, then evict rows before `keep_from`. Reusing the overlap avoids
    /// re-decoding thousands of already-formatted rows on every forward
    /// scroll step.
    fn extend_forward(&mut self, keep_from: usize, window_end: usize) -> Result<bool, ParquetError> {
        let cache_end = self.cache_start + self.rows.len();
        let mut appended = self.decode_rows(cache_end, window_end)?;
        let loaded = !appended.is_empty();
        self.rows.append(&mut appended);

        let evict = keep_from - self.cache_start;
        if evict > 0 {
            self.rows.drain(..evict);
            self.cache_start = keep_from;
        }
        Ok(loaded)
    }

    /// Prepend rows `[window_start..cache_start)` to the cache, keeping the
    /// overlap, then drop rows past `window_end` to bound cache memory
    /// during long backward scrolls.
    fn extend_backward(
        &mut self,
        window_start: usize,
        window_end: usize,
    ) -> Result<bool, ParquetError> {
        let mut prepended = self.decode_rows(window_start, self.cache_start)?;
        let loaded = !prepended.is_empty();
        prepended.append(&mut self.rows);
        self.rows = prepended;
        self.cache_start = window_start;
        self.rows.truncate(window_end - self.cache_start);
        Ok(loaded)
    }

    /// Map a global row range to the row groups covering it, plus a selection
    /// that skips the unwanted head and tail rows inside those groups.
    /// Skipped rows are never decoded, which matters when row groups hold
    /// far more rows than a window (writers commonly produce ~1M-row groups).
    fn plan_read(&self, from: usize, up_to: usize) -> (Vec<usize>, RowSelection) {
        let mut row_groups = Vec::new();
        let mut selectors = Vec::new();
        let mut group_start = 0;

        for (index, &size) in self.row_group_sizes.iter().enumerate() {
            let group_end = group_start + size;
            if group_start < up_to && group_end > from {
                row_groups.push(index);
                let select_from = from.max(group_start);
                let select_to = up_to.min(group_end);
                if select_from > group_start {
                    selectors.push(RowSelector::skip(select_from - group_start));
                }
                selectors.push(RowSelector::select(select_to - select_from));
                if group_end > select_to {
                    selectors.push(RowSelector::skip(group_end - select_to));
                }
            }
            group_start = group_end;
        }

        (row_groups, RowSelection::from(selectors))
    }
}

/// A row the footer promises but the data pages cannot deliver.
fn error_row(num_columns: usize) -> Vec<String> {
    let mut row = vec![String::new(); num_columns];
    if let Some(first) = row.first_mut() {
        *first = "<decode error>".to_string();
    }
    row
}

/// Convert a batch to display strings and append them to `rows`.
fn append_batch(batch: &RecordBatch, rows: &mut Vec<Vec<String>>) -> Result<(), ArrowError> {
    let options = FormatOptions::default();
    let formatters: Vec<CellFormatter> = batch
        .columns()
        .iter()
        .map(|column| CellFormatter::new(column, &options))
        .collect::<Result<_, _>>()?;

    for row in 0..batch.num_rows() {
        rows.push(formatters.iter().map(|f| f.cell(row)).collect());
    }

    Ok(())
}

/// How one column renders its cells.
enum CellFormatter<'a> {
    /// Binary blobs render as a size placeholder — a hex dump of a
    /// multi-megabyte value is unreadable and expensive to build.
    /// Owned because dictionary-encoded binary is decoded to plain
    /// binary first.
    ByteLength(ArrayRef),
    /// Everything else goes through arrow's formatter, which handles
    /// timestamps, dates, decimals, and nested types.
    Display(ArrayFormatter<'a>),
}

impl<'a> CellFormatter<'a> {
    fn new(column: &'a ArrayRef, options: &'a FormatOptions<'a>) -> Result<Self, ArrowError> {
        if let Some(binary) = as_binary_column(column)? {
            return Ok(Self::ByteLength(binary));
        }
        Ok(Self::Display(ArrayFormatter::try_new(
            column.as_ref(),
            options,
        )?))
    }

    fn cell(&self, row: usize) -> String {
        match self {
            Self::ByteLength(array) => {
                if array.is_null(row) {
                    String::new()
                } else {
                    bytes_placeholder(byte_length(array, row))
                }
            }
            Self::Display(formatter) => formatter.value(row).to_string(),
        }
    }
}

fn is_binary(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::FixedSizeBinary(_)
    )
}

/// Resolve a column to its plain binary form when it holds binary data,
/// directly or behind dictionary encoding. `None` for non-binary columns.
fn as_binary_column(column: &ArrayRef) -> Result<Option<ArrayRef>, ArrowError> {
    match column.data_type() {
        data_type if is_binary(data_type) => Ok(Some(column.clone())),
        DataType::Dictionary(_, value_type) if is_binary(value_type) => {
            Ok(Some(cast(column.as_ref(), value_type)?))
        }
        _ => Ok(None),
    }
}

fn byte_length(array: &ArrayRef, row: usize) -> usize {
    match array.data_type() {
        DataType::Binary => array.as_binary::<i32>().value(row).len(),
        DataType::LargeBinary => array.as_binary::<i64>().value(row).len(),
        DataType::BinaryView => array.as_binary_view().value(row).len(),
        DataType::FixedSizeBinary(size) => *size as usize,
        _ => 0,
    }
}

impl DataSource for ParquetDataSource {
    fn headers(&self) -> &[String] {
        &self.headers
    }

    fn get_row(&self, index: usize) -> Option<&Vec<String>> {
        if index < self.cache_start {
            return None;
        }
        self.rows.get(index - self.cache_start)
    }

    fn known_row_count(&self) -> usize {
        self.total_rows
    }

    /// The footer records the exact row count, so the total is final
    /// from the moment the file is opened.
    fn is_eof(&self) -> bool {
        true
    }

    fn ensure_rows_loaded(&mut self, from: usize, up_to: usize) -> bool {
        let cache_end = self.cache_start + self.rows.len();
        if from >= self.cache_start && up_to.min(self.total_rows) <= cache_end {
            return false;
        }

        tracing::debug!(
            from,
            up_to,
            cache_start = self.cache_start,
            cache_end,
            "ensure_rows_loaded: cache miss"
        );

        let window_start = from.saturating_sub(READ_BEHIND_ROWS);
        let window_end = up_to.max(from + READ_AHEAD_ROWS).min(self.total_rows);

        let result = if self.rows.is_empty() {
            self.load_window(window_start, window_end)
        } else if window_start >= self.cache_start
            && window_start <= cache_end
            && window_end > cache_end
        {
            self.extend_forward(window_start, window_end)
        } else if window_end >= self.cache_start
            && window_end <= cache_end
            && window_start < self.cache_start
        {
            self.extend_backward(window_start, window_end)
        } else {
            self.load_window(window_start, window_end)
        };

        match result {
            Ok(loaded) => loaded,
            Err(e) => {
                tracing::warn!(%e, from, up_to, "failed to load parquet rows");
                false
            }
        }
    }
}

impl DataView for ParquetDataSource {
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
    use crate::columns::MIN_COLUMN_WIDTH;
    use arrow::array::{
        BinaryArray, BooleanArray, DictionaryArray, Float64Array, Int32Array, Int64Array,
        StringArray, TimestampMillisecondArray,
    };
    use parquet::arrow::ArrowWriter;
    use parquet::file::properties::WriterProperties;
    use std::io::Write;
    use std::sync::Arc;
    use tempfile::NamedTempFile;

    fn write_parquet(batch: &RecordBatch, max_row_group_size: usize) -> NamedTempFile {
        let file = NamedTempFile::new().unwrap();
        let props = WriterProperties::builder()
            .set_max_row_group_size(max_row_group_size)
            .build();
        let mut writer =
            ArrowWriter::try_new(file.reopen().unwrap(), batch.schema(), Some(props)).unwrap();
        writer.write(batch).unwrap();
        writer.close().unwrap();
        file
    }

    /// A `name`/`age` batch with `count` rows: `Name0..NameN`, ages `0..N`.
    fn people_batch(count: i32) -> RecordBatch {
        let names: StringArray = (0..count).map(|i| Some(format!("Name{}", i))).collect();
        let ages = Int32Array::from_iter_values(0..count);
        RecordBatch::try_from_iter(vec![
            ("name", Arc::new(names) as ArrayRef),
            ("age", Arc::new(ages) as ArrayRef),
        ])
        .unwrap()
    }

    #[test]
    fn test_headers_extracted() {
        let file = write_parquet(&people_batch(3), 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert_eq!(source.headers(), &["name", "age"]);
    }

    #[test]
    fn test_total_row_count_known_immediately() {
        // 200 rows in 50-row groups: more rows than the initial sample,
        // yet the count must be exact and final right away
        let file = write_parquet(&people_batch(200), 50);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert_eq!(source.known_row_count(), 200);
        assert!(source.is_eof());
        assert_eq!(source.row_group_sizes, vec![50, 50, 50, 50]);
    }

    #[test]
    fn test_rows_loaded_on_creation() {
        let file = write_parquet(&people_batch(3), 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert_eq!(
            source.get_row(0),
            Some(&vec!["Name0".to_string(), "0".to_string()])
        );
        assert_eq!(
            source.get_row(2),
            Some(&vec!["Name2".to_string(), "2".to_string()])
        );
    }

    #[test]
    fn test_load_window_skips_into_row_group() {
        let file = write_parquet(&people_batch(200), 50);
        let mut source = ParquetDataSource::new(file.path()).unwrap();

        // Rows 120..130 live in the middle of the third row group
        assert!(source.load_window(120, 130).unwrap());

        assert!(source.get_row(119).is_none());
        assert_eq!(source.get_row(120).unwrap()[0], "Name120");
        assert_eq!(source.get_row(129).unwrap()[0], "Name129");
        assert!(source.get_row(130).is_none());
    }

    #[test]
    fn test_load_window_spans_row_groups() {
        let file = write_parquet(&people_batch(200), 50);
        let mut source = ParquetDataSource::new(file.path()).unwrap();

        // 45..155 covers a tail, two full groups, and a head
        assert!(source.load_window(45, 155).unwrap());

        assert_eq!(source.get_row(45).unwrap()[0], "Name45");
        assert_eq!(source.get_row(100).unwrap()[0], "Name100");
        assert_eq!(source.get_row(154).unwrap()[0], "Name154");
        assert!(source.get_row(155).is_none());
    }

    #[test]
    fn test_ensure_rows_loaded_seeks_and_caches() {
        let file = write_parquet(&people_batch(200), 50);
        let mut source = ParquetDataSource::new(file.path()).unwrap();

        // Initial cache holds only the sample; row 150 is a miss
        assert!(source.ensure_rows_loaded(150, 160));
        assert_eq!(source.get_row(150).unwrap()[0], "Name150");

        // Second request for the same window is served from cache
        assert!(!source.ensure_rows_loaded(150, 160));
    }

    #[test]
    fn test_extend_forward_keeps_cached_rows() {
        let file = write_parquet(&people_batch(200), 50);
        let mut source = ParquetDataSource::new(file.path()).unwrap();

        // The miss overlaps the initial [0..100) cache, so the window must
        // grow forward without discarding the already-decoded head
        assert!(source.ensure_rows_loaded(150, 160));

        assert_eq!(source.get_row(0).unwrap()[0], "Name0");
        assert_eq!(source.get_row(199).unwrap()[0], "Name199");
    }

    #[test]
    fn test_extend_backward_prepends_rows() {
        let file = write_parquet(&people_batch(200), 50);
        let mut source = ParquetDataSource::new(file.path()).unwrap();

        // Cache only the tail, then scroll back toward the start
        source.load_window(120, 200).unwrap();
        assert!(source.ensure_rows_loaded(100, 110));

        assert_eq!(source.get_row(100).unwrap()[0], "Name100");
        // The old tail rows survived the prepend
        assert_eq!(source.get_row(199).unwrap()[0], "Name199");
    }

    #[test]
    fn test_ensure_rows_loaded_past_end_is_noop() {
        let file = write_parquet(&people_batch(10), 1000);
        let mut source = ParquetDataSource::new(file.path()).unwrap();

        // The viewport routinely requests past the end of short files
        assert!(!source.ensure_rows_loaded(0, 1000));
        assert_eq!(source.get_row(9).unwrap()[0], "Name9");
    }

    #[test]
    fn test_get_row_out_of_bounds() {
        let file = write_parquet(&people_batch(2), 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert!(source.get_row(0).is_some());
        assert!(source.get_row(1).is_some());
        assert!(source.get_row(2).is_none());
        assert!(source.get_row(100).is_none());
    }

    #[test]
    fn test_various_data_types() {
        let batch = RecordBatch::try_from_iter(vec![
            (
                "bool_field",
                Arc::new(BooleanArray::from(vec![true])) as ArrayRef,
            ),
            (
                "long_field",
                Arc::new(Int64Array::from(vec![9999999999i64])) as ArrayRef,
            ),
            (
                // A value needing full f64 precision, so a formatter that
                // loses digits (e.g. via f32) fails this test
                "double_field",
                Arc::new(Float64Array::from(vec![0.1234567890123456])) as ArrayRef,
            ),
            (
                "ts_field",
                Arc::new(TimestampMillisecondArray::from(vec![0i64])) as ArrayRef,
            ),
            (
                "bytes_field",
                Arc::new(BinaryArray::from_vec(vec![&[1u8, 2, 3, 4]])) as ArrayRef,
            ),
        ])
        .unwrap();
        let file = write_parquet(&batch, 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        let row = source.get_row(0).unwrap();
        assert_eq!(row[0], "true");
        assert_eq!(row[1], "9999999999");
        assert_eq!(row[2], "0.1234567890123456");
        assert!(row[3].starts_with("1970-01-01T00:00:00"));
        assert_eq!(row[4], "<4 bytes>");
    }

    #[test]
    fn test_dictionary_encoded_binary_as_length() {
        let values = BinaryArray::from_vec(vec![&[1u8, 2, 3, 4] as &[u8], &[5u8, 6]]);
        let keys = Int32Array::from(vec![0, 1, 0]);
        let dict = DictionaryArray::new(keys, Arc::new(values));
        let batch =
            RecordBatch::try_from_iter(vec![("payload", Arc::new(dict) as ArrayRef)]).unwrap();
        let file = write_parquet(&batch, 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert_eq!(source.get_row(0).unwrap()[0], "<4 bytes>");
        assert_eq!(source.get_row(1).unwrap()[0], "<2 bytes>");
        assert_eq!(source.get_row(2).unwrap()[0], "<4 bytes>");
    }

    #[test]
    fn test_nullable_fields() {
        let ids = Int32Array::from(vec![1, 2]);
        let names = StringArray::from(vec![Some("Alice"), None]);
        let batch = RecordBatch::try_from_iter_with_nullable(vec![
            ("id", Arc::new(ids) as ArrayRef, false),
            ("optional_name", Arc::new(names) as ArrayRef, true),
        ])
        .unwrap();
        let file = write_parquet(&batch, 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert_eq!(source.headers(), &["id", "optional_name"]);
        assert_eq!(
            source.get_row(0),
            Some(&vec!["1".to_string(), "Alice".to_string()])
        );
        assert_eq!(
            source.get_row(1),
            Some(&vec!["2".to_string(), "".to_string()])
        );
    }

    #[test]
    fn test_empty_file_keeps_headers() {
        let names = StringArray::from(Vec::<&str>::new());
        let batch =
            RecordBatch::try_from_iter(vec![("name", Arc::new(names) as ArrayRef)]).unwrap();
        let file = write_parquet(&batch, 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert_eq!(source.headers(), &["name"]);
        assert_eq!(source.known_row_count(), 0);
        assert!(source.is_eof());
        assert!(source.get_row(0).is_none());
    }

    #[test]
    fn test_file_not_found() {
        let result = ParquetDataSource::new(Path::new("/nonexistent/path.parquet"));
        assert!(result.is_err());
    }

    #[test]
    fn test_truncated_file_fails_to_open() {
        let file = write_parquet(&people_batch(100), 1000);
        let bytes = std::fs::read(file.path()).unwrap();

        let mut truncated = NamedTempFile::new().unwrap();
        truncated.write_all(&bytes[..bytes.len() / 2]).unwrap();
        truncated.flush().unwrap();

        assert!(ParquetDataSource::new(truncated.path()).is_err());
    }

    #[test]
    fn test_corrupt_data_pages_show_error_rows() {
        let file = write_parquet(&people_batch(10), 1000);
        let mut bytes = std::fs::read(file.path()).unwrap();
        // Wreck the first data page (right after the "PAR1" magic) while
        // leaving the footer intact, so the file opens but cannot decode
        for byte in &mut bytes[4..40] {
            *byte = 0;
        }

        let mut corrupt = NamedTempFile::new().unwrap();
        corrupt.write_all(&bytes).unwrap();
        corrupt.flush().unwrap();

        let source = ParquetDataSource::new(corrupt.path()).unwrap();

        assert_eq!(source.known_row_count(), 10);
        assert_eq!(source.get_row(0).unwrap()[0], "<decode error>");
        assert_eq!(source.get_row(9).unwrap()[0], "<decode error>");
    }

    #[test]
    fn test_column_widths_minimum() {
        let file = write_parquet(&people_batch(2), 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        for width in source.columns().widths() {
            assert!(*width >= MIN_COLUMN_WIDTH);
        }
    }
}

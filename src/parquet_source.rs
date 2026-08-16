use crate::cell::{error_row, CellBytes, CellValue, IntWidth, Row};
use crate::columns::SAMPLE_ROWS;
use crate::data_source::{CellContent, CellExtent, CellReader, DataSource};
use crate::row_cache::{RowCache, READ_AHEAD_ROWS};
use arrow::array::{
    Array, ArrayRef, AsArray, Float32Array, Float64Array, Int64Array, RecordBatch, UInt64Array,
};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Float32Type, Float64Type, Int64Type, UInt64Type};
use arrow::error::ArrowError;
use arrow::util::display::{ArrayFormatter, FormatOptions};
use parquet::arrow::arrow_reader::{
    ArrowReaderMetadata, ParquetRecordBatchReaderBuilder, RowSelection, RowSelector,
};
use parquet::arrow::ProjectionMask;
use parquet::errors::ParquetError;
use std::fmt::Write;
use std::fs::File;
use std::ops::Range;
use std::path::Path;
use std::time::{Duration, Instant};

/// Rows decoded before the requested window. Without it, scrolling upward
/// would fall just below the cache on every step and reload per row.
const READ_BEHIND_ROWS: usize = 5_000;

/// While the viewport stays on failed rows, wait this long between decode
/// retries, so permanent corruption costs an occasional attempt instead of
/// a full window re-decode on every scroll event.
const FAILED_RETRY_COOLDOWN: Duration = Duration::from_secs(2);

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
    /// Row counts per row group, in file order — the seek index mapping
    /// global row offsets to row groups.
    row_group_sizes: Vec<usize>,
    total_rows: usize,
    cache: RowCache,
    /// Rows currently served as `<decode error>` placeholders. They satisfy
    /// the cache like normal rows, but a request touching them decodes
    /// again, so a transient read error heals instead of being cached
    /// until eviction. Kept within the cache window — see
    /// [`Self::clamp_failed_to_cache`].
    failed_rows: Option<Range<usize>>,
    /// When the last retry of the failed rows itself failed again. Gates
    /// the next retry: leaving the failed region clears it, staying on it
    /// retries only after [`FAILED_RETRY_COOLDOWN`].
    last_failed_retry: Option<Instant>,
}

/// A decoded window plus the suffix (in global row indexes) that could not
/// be decoded and was padded with placeholder rows.
struct DecodedRows {
    rows: Vec<Row>,
    failed: Option<Range<usize>>,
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
            row_group_sizes,
            total_rows,
            cache: RowCache::new(),
            failed_rows: None,
            last_failed_retry: None,
        };

        source.load_window(0, SAMPLE_ROWS)?;

        tracing::debug!(
            total_rows = source.total_rows,
            row_groups = source.row_group_sizes.len(),
            "ParquetDataSource::new complete"
        );

        Ok(source)
    }

    /// Decode rows `[from..up_to)` into cell rows.
    ///
    /// Failing to construct the reader is an error, but a batch that fails
    /// mid-decode is not: the remaining rows are filled with an error
    /// placeholder. Dropping them instead would misalign every row below,
    /// and leaving the window short would make the cache unable to satisfy
    /// the range, re-running the failing decode on every scroll event.
    /// The padded suffix is reported back so a later request can retry
    /// exactly those rows.
    fn decode_rows(&self, from: usize, up_to: usize) -> Result<DecodedRows, ParquetError> {
        if from >= up_to {
            return Ok(DecodedRows {
                rows: Vec::new(),
                failed: None,
            });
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
            match batch {
                Ok(batch) => append_batch(&batch, &mut rows),
                Err(e) => {
                    tracing::warn!(%e, from, up_to, "failed to decode parquet batch, padding window with error rows");
                    break;
                }
            }
        }
        // Batches only ever append whole rows, so everything before the
        // padding is intact data
        let decoded = rows.len();
        while rows.len() < expected {
            rows.push(error_row(self.headers.len()));
        }
        let failed = (decoded < expected).then(|| (from + decoded)..up_to);

        tracing::debug!(
            from,
            up_to,
            rows = rows.len(),
            elapsed_ms = start.elapsed().as_millis() as u64,
            "decode_rows"
        );

        Ok(DecodedRows { rows, failed })
    }

    /// Decode rows `[from..up_to)` into the cache, replacing previous contents.
    fn load_window(&mut self, from: usize, up_to: usize) -> Result<bool, ParquetError> {
        let from = from.min(self.total_rows);
        let up_to = up_to.min(self.total_rows);
        if from >= up_to {
            return Ok(false);
        }

        let decoded = self.decode_rows(from, up_to)?;
        self.cache.replace(from, decoded.rows);
        // The old window is gone, so any previously failed rows are either
        // re-decoded here or evicted; only this decode's failures remain
        self.failed_rows = decoded.failed;
        Ok(true)
    }

    /// Grow the cache to `window_end`, decoding only rows past the current
    /// end, then evict rows before `keep_from`. Reusing the overlap avoids
    /// re-decoding thousands of already-formatted rows on every forward
    /// scroll step.
    fn extend_forward(&mut self, keep_from: usize, window_end: usize) -> Result<bool, ParquetError> {
        let decoded = self.decode_rows(self.cache.end(), window_end)?;
        let loaded = !decoded.rows.is_empty();
        self.cache.append(decoded.rows);
        self.cache.evict_before(keep_from);
        self.failed_rows = merge_failed(self.failed_rows.take(), decoded.failed);
        self.clamp_failed_to_cache();
        Ok(loaded)
    }

    /// Prepend rows `[window_start..cache start)` to the cache, keeping the
    /// overlap, then drop rows past `window_end` to bound cache memory
    /// during long backward scrolls.
    fn extend_backward(
        &mut self,
        window_start: usize,
        window_end: usize,
    ) -> Result<bool, ParquetError> {
        let decoded = self.decode_rows(window_start, self.cache.start())?;
        let loaded = !decoded.rows.is_empty();
        self.cache.prepend(window_start, decoded.rows);
        self.cache.truncate_end(window_end);
        self.failed_rows = merge_failed(self.failed_rows.take(), decoded.failed);
        self.clamp_failed_to_cache();
        Ok(loaded)
    }

    /// Placeholders can only be served from the cache: once evicted, any
    /// later access misses the cache and decodes afresh, so failed rows
    /// outside the window need no tracking — and keeping them would force
    /// needless full reloads over healthy re-decoded data.
    fn clamp_failed_to_cache(&mut self) {
        self.failed_rows = self.failed_rows.take().and_then(|failed| {
            let start = failed.start.max(self.cache.start());
            let end = failed.end.min(self.cache.end());
            (start < end).then_some(start..end)
        });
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

/// Reads one binary value, narrowed to the row and column that hold it: the
/// row selection skips every other row, and the projection keeps neighbouring
/// blob columns from being decoded at all.
///
/// Reads here are stateless, so it carries its own file handle and owes the
/// source nothing once built.
struct ParquetCellReader {
    file: File,
    metadata: ArrowReaderMetadata,
    row_groups: Vec<usize>,
    selection: RowSelection,
    projection: ProjectionMask,
}

impl ParquetCellReader {
    fn read_content(self, extent: CellExtent) -> Result<Option<CellContent>, ParquetError> {
        let mut reader = ParquetRecordBatchReaderBuilder::new_with_metadata(self.file, self.metadata)
            .with_row_groups(self.row_groups)
            .with_row_selection(self.selection)
            .with_projection(self.projection)
            .build()?;

        let Some(batch) = reader.next().transpose()? else {
            return Ok(None);
        };
        let Some(column) = batch.columns().first() else {
            return Ok(None);
        };

        let options = FormatOptions::default();
        let formatter = CellFormatter::new(column, &options)?;
        Ok(formatter
            .binary_value(0)
            .map(|bytes| CellContent::from_slice(bytes, extent)))
    }
}

impl CellReader for ParquetCellReader {
    fn read(self: Box<Self>, extent: CellExtent) -> Option<CellContent> {
        match self.read_content(extent) {
            Ok(content) => content,
            Err(e) => {
                tracing::warn!(%e, "failed to read parquet cell content");
                None
            }
        }
    }
}

/// Union of two failed-row ranges. Rows between them are treated as failed
/// too — over-retrying a few good rows is cheaper than tracking a list of
/// ranges the next successful reload clears anyway.
fn merge_failed(a: Option<Range<usize>>, b: Option<Range<usize>>) -> Option<Range<usize>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.start.min(b.start)..a.end.max(b.end)),
        (a, None) => a,
        (None, b) => b,
    }
}

/// Convert a batch to cell rows and append them to `rows`.
fn append_batch(batch: &RecordBatch, rows: &mut Vec<Row>) {
    let options = FormatOptions::default();
    // A column arrow will not format is that column's problem. Giving up on
    // the batch instead costs every other column in the file, which is a whole
    // table of rows reading `<decode error>` because one of them held a type
    // this build cannot render
    let formatters: Vec<CellFormatter> = batch
        .columns()
        .iter()
        .zip(batch.schema().fields())
        .map(|(column, field)| {
            CellFormatter::new(column, &options).unwrap_or_else(|e| {
                tracing::warn!(
                    %e,
                    column = field.name(),
                    data_type = %column.data_type(),
                    "column has no formatter, showing it as unreadable"
                );
                CellFormatter::Unreadable
            })
        })
        .collect();

    // One buffer for the whole batch: the columns that render through
    // Display would otherwise allocate a String per cell, only to copy it
    // into the cell and drop it
    let mut text = String::new();
    for row in 0..batch.num_rows() {
        rows.push(formatters.iter().map(|f| f.cell(row, &mut text)).collect());
    }
}

/// How one column turns its values into cells.
enum CellFormatter<'a> {
    /// Binary values become [`CellBytes`], sized from the offsets buffer —
    /// never the content — so long blobs cost nothing to keep as a size hint.
    Binary {
        /// The original column, for null checks.
        column: &'a ArrayRef,
        /// Plain binary array holding the values.
        values: ArrayRef,
        /// Per-row index into `values` for dictionary-encoded columns:
        /// resolving through the keys avoids materializing every blob,
        /// which is what a dictionary-to-plain cast would do.
        keys: Option<Vec<usize>>,
    },
    /// Numeric columns, cast once per batch to a canonical width so cells
    /// carry typed numbers instead of pre-rendered text.
    Int {
        array: Int64Array,
        /// Width the column was declared at, kept through the cast.
        width: IntWidth,
    },
    /// u64 is the one integer width i64 cannot hold, so it keeps its own array.
    UInt(UInt64Array),
    Float32(Float32Array),
    Float64(Float64Array),
    /// A column arrow would not give a formatter for, so its cells say so
    /// instead of standing in for the rest of the file's.
    Unreadable,
    /// Everything else goes through arrow's formatter, which handles
    /// timestamps, dates, decimals, and nested types.
    Display {
        /// The original column, for null checks — the formatter would
        /// render nulls as text instead of [`CellValue::Empty`].
        column: &'a ArrayRef,
        formatter: ArrayFormatter<'a>,
    },
}

impl<'a> CellFormatter<'a> {
    fn new(column: &'a ArrayRef, options: &'a FormatOptions<'a>) -> Result<Self, ArrowError> {
        match column.data_type() {
            data_type if is_binary(data_type) => Ok(Self::Binary {
                column,
                values: column.clone(),
                keys: None,
            }),
            DataType::Dictionary(_, value_type) if is_binary(value_type) => {
                let dictionary = column.as_any_dictionary();
                Ok(Self::Binary {
                    column,
                    values: dictionary.values().clone(),
                    keys: Some(dictionary.normalized_keys()),
                })
            }
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32 => Ok(Self::Int {
                array: cast(column, &DataType::Int64)?.as_primitive::<Int64Type>().clone(),
                // The cast widens the values; the schema still says how wide
                // the file declared them, which is what a byte view shows
                width: int_width(column.data_type()),
            }),
            DataType::UInt64 => Ok(Self::UInt(column.as_primitive::<UInt64Type>().clone())),
            // Float16 has no cell shape of its own; f32 holds it exactly
            DataType::Float16 | DataType::Float32 => Ok(Self::Float32(
                cast(column, &DataType::Float32)?.as_primitive::<Float32Type>().clone(),
            )),
            DataType::Float64 => Ok(Self::Float64(
                column.as_primitive::<Float64Type>().clone(),
            )),
            _ => Ok(Self::Display {
                column,
                formatter: ArrayFormatter::try_new(column.as_ref(), options)?,
            }),
        }
    }

    /// `text` is scratch the caller reuses across the batch; see
    /// [`append_batch`].
    fn cell(&self, row: usize, text: &mut String) -> CellValue {
        match self {
            Self::Binary { .. } => match self.binary_value(row) {
                Some(bytes) => CellValue::Bytes(CellBytes::from(bytes)),
                None => CellValue::Empty,
            },
            Self::Unreadable => CellValue::from("<unreadable column>"),
            Self::Int { array, width } => number_cell(array, row, |v| CellValue::int(v, *width)),
            Self::UInt(array) => number_cell(array, row, |v| v.into()),
            Self::Float32(array) => number_cell(array, row, |v| v.into()),
            Self::Float64(array) => number_cell(array, row, |v| v.into()),
            Self::Display { column, formatter } => {
                if column.is_null(row) {
                    CellValue::Empty
                } else {
                    text.clear();
                    let _ = write!(text, "{}", formatter.value(row));
                    CellValue::from(text.as_str())
                }
            }
        }
    }

    /// The bytes behind a binary value, resolved through the dictionary when
    /// the column has one. None for null, and for columns that are not
    /// binary at all.
    ///
    /// The one place that knows how a binary column stores its content: the
    /// size hint a cell shows and the full content a detail view reads are
    /// both taken from here, so they cannot drift apart.
    fn binary_value(&self, row: usize) -> Option<&[u8]> {
        let Self::Binary {
            column,
            values,
            keys,
        } = self
        else {
            return None;
        };
        if column.is_null(row) {
            return None;
        }
        let index = keys.as_ref().map_or(row, |keys| keys[row]);
        Some(byte_value(values, index))
    }
}

fn number_cell<T: arrow::datatypes::ArrowPrimitiveType>(
    array: &arrow::array::PrimitiveArray<T>,
    row: usize,
    to_cell: impl Fn(T::Native) -> CellValue,
) -> CellValue {
    if array.is_null(row) {
        CellValue::Empty
    } else {
        to_cell(array.value(row))
    }
}

/// Width an integer column was declared at. Anything else is a caller error
/// — only integer columns reach this — and 64 bits is the widest guess that
/// cannot lose information.
fn int_width(data_type: &DataType) -> IntWidth {
    match data_type {
        DataType::Int8 | DataType::UInt8 => IntWidth::Bits8,
        DataType::Int16 | DataType::UInt16 => IntWidth::Bits16,
        DataType::Int32 | DataType::UInt32 => IntWidth::Bits32,
        _ => IntWidth::Bits64,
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

/// Value slice built from the offsets buffer alone — taking it reads no
/// content, so a size-only render of a huge blob stays free.
fn byte_value(array: &ArrayRef, row: usize) -> &[u8] {
    match array.data_type() {
        DataType::Binary => array.as_binary::<i32>().value(row),
        DataType::LargeBinary => array.as_binary::<i64>().value(row),
        DataType::BinaryView => array.as_binary_view().value(row),
        DataType::FixedSizeBinary(_) => array.as_fixed_size_binary().value(row),
        _ => &[],
    }
}

impl DataSource for ParquetDataSource {
    fn headers(&self) -> &[String] {
        &self.headers
    }

    fn get_row(&self, index: usize) -> Option<&Row> {
        self.cache.get(index)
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
        // Callers routinely ask beyond the end; the total is always exact
        let up_to_clamped = up_to.min(self.total_rows);

        // Placeholder rows satisfy the cache like normal rows, but serving
        // them again would make one transient read error permanent — a
        // request touching them forces a fresh decode instead
        let touches_failed = self
            .failed_rows
            .as_ref()
            .is_some_and(|failed| from < failed.end && up_to_clamped > failed.start);
        if !touches_failed {
            // Out of the broken region: the next visit gets a fresh attempt
            self.last_failed_retry = None;
        }
        // One attempt per visit, then one per cooldown while staying, so a
        // permanently corrupt page costs an occasional re-decode instead of
        // one on every scroll event
        let retry_failed = touches_failed
            && self
                .last_failed_retry
                .is_none_or(|last| last.elapsed() >= FAILED_RETRY_COOLDOWN);
        if !retry_failed && self.cache.covers(from, up_to_clamped) {
            return false;
        }

        tracing::debug!(
            from,
            up_to,
            retry_failed,
            cache_start = self.cache.start(),
            cache_end = self.cache.end(),
            "ensure_rows_loaded: cache miss"
        );

        let window_start = from.saturating_sub(READ_BEHIND_ROWS);
        let window_end = up_to.max(from + READ_AHEAD_ROWS).min(self.total_rows);

        // The extend paths keep existing cached rows, so retrying failed
        // rows needs the full reload
        let result = if retry_failed || self.cache.is_empty() {
            self.load_window(window_start, window_end)
        } else if window_start >= self.cache.start()
            && window_start <= self.cache.end()
            && window_end > self.cache.end()
        {
            self.extend_forward(window_start, window_end)
        } else if window_end >= self.cache.start()
            && window_end <= self.cache.end()
            && window_start < self.cache.start()
        {
            self.extend_backward(window_start, window_end)
        } else {
            self.load_window(window_start, window_end)
        };

        if retry_failed {
            // Still failing starts the cooldown; a healed decode leaves
            // nothing to gate
            self.last_failed_retry = self.failed_rows.as_ref().map(|_| Instant::now());
        }

        match result {
            Ok(loaded) => loaded,
            Err(e) => {
                tracing::warn!(%e, from, up_to, "failed to load parquet rows");
                false
            }
        }
    }

    fn cell_reader(&self, row: usize, column: usize) -> Option<Box<dyn CellReader>> {
        // Bounds are checked here rather than left to the reader: a
        // projection over a column the schema does not have panics
        if row >= self.total_rows || column >= self.headers.len() {
            return None;
        }

        let (row_groups, selection) = self.plan_read(row, row + 1);
        Some(Box::new(ParquetCellReader {
            file: self.file.try_clone().ok()?,
            metadata: self.metadata.clone(),
            row_groups,
            selection,
            // Headers come from the arrow schema's top-level fields, which
            // are the parquet schema's roots in the same order
            projection: ProjectionMask::roots(self.metadata.parquet_schema(), [column]),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{
        BinaryArray, BooleanArray, DictionaryArray, FixedSizeBinaryArray, Float64Array, Int32Array,
        Int64Array, StringArray, TimestampMicrosecondArray, TimestampMillisecondArray,
    };
    use parquet::arrow::ArrowWriter;
    use parquet::file::properties::WriterProperties;
    use std::io::Write;
    use std::sync::Arc;
    use tempfile::NamedTempFile;

    /// The content a detail window would read for one cell.
    fn cell_bytes(source: &ParquetDataSource, row: usize, column: usize) -> Option<Vec<u8>> {
        source
            .cell_reader(row, column)
            .and_then(|reader| reader.read(CellExtent::Whole))
            .map(|content| content.bytes)
    }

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

        assert_eq!(source.get_row(0), Some(&vec!["Name0".into(), 0i32.into()]));
        assert_eq!(source.get_row(2), Some(&vec!["Name2".into(), 2i32.into()]));
    }

    #[test]
    fn test_load_window_skips_into_row_group() {
        let file = write_parquet(&people_batch(200), 50);
        let mut source = ParquetDataSource::new(file.path()).unwrap();

        // Rows 120..130 live in the middle of the third row group
        assert!(source.load_window(120, 130).unwrap());

        assert!(source.get_row(119).is_none());
        assert_eq!(source.get_row(120).unwrap()[0], "Name120".into());
        assert_eq!(source.get_row(129).unwrap()[0], "Name129".into());
        assert!(source.get_row(130).is_none());
    }

    #[test]
    fn test_load_window_spans_row_groups() {
        let file = write_parquet(&people_batch(200), 50);
        let mut source = ParquetDataSource::new(file.path()).unwrap();

        // 45..155 covers a tail, two full groups, and a head
        assert!(source.load_window(45, 155).unwrap());

        assert_eq!(source.get_row(45).unwrap()[0], "Name45".into());
        assert_eq!(source.get_row(100).unwrap()[0], "Name100".into());
        assert_eq!(source.get_row(154).unwrap()[0], "Name154".into());
        assert!(source.get_row(155).is_none());
    }

    #[test]
    fn test_ensure_rows_loaded_seeks_and_caches() {
        let file = write_parquet(&people_batch(200), 50);
        let mut source = ParquetDataSource::new(file.path()).unwrap();

        // Initial cache holds only the sample; row 150 is a miss
        assert!(source.ensure_rows_loaded(150, 160));
        assert_eq!(source.get_row(150).unwrap()[0], "Name150".into());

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

        assert_eq!(source.get_row(0).unwrap()[0], "Name0".into());
        assert_eq!(source.get_row(199).unwrap()[0], "Name199".into());
    }

    #[test]
    fn test_extend_backward_prepends_rows() {
        let file = write_parquet(&people_batch(200), 50);
        let mut source = ParquetDataSource::new(file.path()).unwrap();

        // Cache only the tail, then scroll back toward the start
        source.load_window(120, 200).unwrap();
        assert!(source.ensure_rows_loaded(100, 110));

        assert_eq!(source.get_row(100).unwrap()[0], "Name100".into());
        // The old tail rows survived the prepend
        assert_eq!(source.get_row(199).unwrap()[0], "Name199".into());
    }

    #[test]
    fn test_ensure_rows_loaded_past_end_is_noop() {
        let file = write_parquet(&people_batch(10), 1000);
        let mut source = ParquetDataSource::new(file.path()).unwrap();

        // The viewport routinely requests past the end of short files
        assert!(!source.ensure_rows_loaded(0, 1000));
        assert_eq!(source.get_row(9).unwrap()[0], "Name9".into());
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
        assert_eq!(row[0], "true".into());
        assert_eq!(row[1], 9999999999i64.into());
        assert_eq!(row[2], 0.1234567890123456f64.into());
        assert!(row[3].to_string().starts_with("1970-01-01T00:00:00"));
        assert_eq!(row[4], CellValue::Bytes(CellBytes::Inline(vec![1, 2, 3, 4])));
    }

    #[test]
    fn test_a_timestamp_adjusted_to_utc_reads_as_a_time() {
        // Every writer that records an instant produces this column — a
        // TIMESTAMP with isAdjustedToUTC, which arrow names a zone for. Without
        // a zone database to look the name up in, formatting it fails, and a
        // column that cannot be formatted used to take the whole batch with it
        let batch = RecordBatch::try_from_iter(vec![
            (
                "received_at",
                Arc::new(
                    TimestampMicrosecondArray::from(vec![1_700_000_000_000_000i64])
                        .with_timezone("UTC"),
                ) as ArrayRef,
            ),
            (
                "doc_id",
                Arc::new(Int64Array::from(vec![7i64])) as ArrayRef,
            ),
        ])
        .unwrap();
        let file = write_parquet(&batch, 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        let row = source.get_row(0).unwrap();
        assert!(
            row[0].to_string().starts_with("2023-11-14T22:13:20"),
            "{}",
            row[0]
        );
        // The column beside it decoded too, rather than every cell in the row
        // becoming an error
        assert_eq!(row[1], 7i64.into());
    }

    #[test]
    fn test_a_column_with_no_formatter_does_not_cost_the_others() {
        // A zone no database knows stands in for any type this build cannot
        // render: the column says so, and the row is otherwise the file's
        let batch = RecordBatch::try_from_iter(vec![
            (
                "when",
                Arc::new(
                    TimestampMicrosecondArray::from(vec![0i64]).with_timezone("Not/AZone"),
                ) as ArrayRef,
            ),
            ("id", Arc::new(Int64Array::from(vec![7i64])) as ArrayRef),
        ])
        .unwrap();

        let mut rows = Vec::new();
        append_batch(&batch, &mut rows);

        assert_eq!(rows[0][0], CellValue::from("<unreadable column>"));
        assert_eq!(rows[0][1], 7i64.into());
    }

    #[test]
    fn test_uint64_beyond_i64_range() {
        let batch = RecordBatch::try_from_iter(vec![(
            "u",
            Arc::new(UInt64Array::from(vec![u64::MAX])) as ArrayRef,
        )])
        .unwrap();
        let file = write_parquet(&batch, 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert_eq!(source.get_row(0).unwrap()[0], u64::MAX.into());
        assert_eq!(source.get_row(0).unwrap()[0].to_string(), "18446744073709551615");
    }

    #[test]
    fn test_float32_keeps_its_own_precision() {
        let batch = RecordBatch::try_from_iter(vec![(
            "f",
            Arc::new(Float32Array::from(vec![0.1f32])) as ArrayRef,
        )])
        .unwrap();
        let file = write_parquet(&batch, 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        // Widened to f64 this would render as 0.10000000149011612
        assert_eq!(source.get_row(0).unwrap()[0], 0.1f32.into());
        assert_eq!(source.get_row(0).unwrap()[0].to_string(), "0.1");
    }

    #[test]
    fn test_binary_lengths() {
        let short = vec![1u8, 2, 3, 4];
        let digest = vec![0x5au8; 32];
        let blob = vec![0u8; 4096];
        let values = BinaryArray::from_vec(vec![&short, &digest, &blob]);
        let batch =
            RecordBatch::try_from_iter(vec![("data", Arc::new(values) as ArrayRef)]).unwrap();
        let file = write_parquet(&batch, 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert_eq!(source.get_row(0).unwrap()[0].to_string(), "01020304");
        assert_eq!(source.get_row(1).unwrap()[0].to_string(), "5a".repeat(32));
        assert_eq!(source.get_row(2).unwrap()[0], CellValue::Bytes(CellBytes::Size(4096)));
    }

    #[test]
    fn test_fixed_size_binary_as_hex() {
        // UUID-sized values must show their content, not just a size hint
        let values =
            FixedSizeBinaryArray::try_from_iter(vec![[0xabu8; 16], [0x01u8; 16]].into_iter())
                .unwrap();
        let batch =
            RecordBatch::try_from_iter(vec![("uuid", Arc::new(values) as ArrayRef)]).unwrap();
        let file = write_parquet(&batch, 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert_eq!(source.get_row(0).unwrap()[0].to_string(), "ab".repeat(16));
        assert_eq!(source.get_row(1).unwrap()[0].to_string(), "01".repeat(16));
    }

    #[test]
    fn test_long_fixed_size_binary_as_size_hint() {
        // Longer than MAX_HEX_BYTES: the size comes from the type itself
        let values =
            FixedSizeBinaryArray::try_from_iter(vec![[0xffu8; 64]].into_iter()).unwrap();
        let batch =
            RecordBatch::try_from_iter(vec![("sig", Arc::new(values) as ArrayRef)]).unwrap();
        let file = write_parquet(&batch, 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert_eq!(source.get_row(0).unwrap()[0].to_string(), "<64 bytes>");
    }

    #[test]
    fn test_cell_bytes_reads_a_blob_the_cache_dropped() {
        // Two rows of distinct content, both past the size-hint threshold
        let values = BinaryArray::from_vec(vec![&[0xaau8; 40] as &[u8], &[0xbbu8; 50]]);
        let batch =
            RecordBatch::try_from_iter(vec![("payload", Arc::new(values) as ArrayRef)]).unwrap();
        let file = write_parquet(&batch, 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        // The row itself knows only the size
        assert_eq!(source.get_row(1).unwrap()[0].to_string(), "<50 bytes>");
        // Reading goes back to the file for the content, and lands on the
        // row that was asked for
        assert_eq!(cell_bytes(&source, 1, 0), Some(vec![0xbb; 50]));
        assert_eq!(cell_bytes(&source, 0, 0), Some(vec![0xaa; 40]));
    }

    #[test]
    fn test_cell_bytes_across_row_groups() {
        // One row per group: reading row 2 must select the third group
        let values =
            BinaryArray::from_vec(vec![&[1u8; 40] as &[u8], &[2u8; 40], &[3u8; 40], &[4u8; 40]]);
        let batch =
            RecordBatch::try_from_iter(vec![("payload", Arc::new(values) as ArrayRef)]).unwrap();
        let file = write_parquet(&batch, 1);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert_eq!(cell_bytes(&source, 2, 0), Some(vec![3u8; 40]));
    }

    #[test]
    fn test_cell_bytes_of_dictionary_encoded_binary() {
        let values = BinaryArray::from_vec(vec![&[0xaau8; 40] as &[u8], &[0xbbu8; 40]]);
        let keys = Int32Array::from(vec![0, 1, 0]);
        let dict = DictionaryArray::new(keys, Arc::new(values));
        let batch =
            RecordBatch::try_from_iter(vec![("payload", Arc::new(dict) as ArrayRef)]).unwrap();
        let file = write_parquet(&batch, 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        // Row 2 shares row 0's dictionary entry
        assert_eq!(cell_bytes(&source, 2, 0), Some(vec![0xaa; 40]));
    }

    #[test]
    fn test_cell_bytes_picks_the_asked_for_column() {
        let first = BinaryArray::from_vec(vec![&[0x11u8; 40] as &[u8]]);
        let second = BinaryArray::from_vec(vec![&[0x22u8; 40] as &[u8]]);
        let batch = RecordBatch::try_from_iter(vec![
            ("first", Arc::new(first) as ArrayRef),
            ("second", Arc::new(second) as ArrayRef),
        ])
        .unwrap();
        let file = write_parquet(&batch, 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert_eq!(cell_bytes(&source, 0, 1), Some(vec![0x22; 40]));
    }

    #[test]
    fn test_cell_bytes_of_a_non_binary_column_is_none() {
        let file = write_parquet(&people_batch(3), 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert_eq!(cell_bytes(&source, 0, 0), None);
    }

    #[test]
    fn test_cell_bytes_out_of_range_is_none() {
        let values = BinaryArray::from_vec(vec![&[0xaau8; 40] as &[u8]]);
        let batch =
            RecordBatch::try_from_iter(vec![("payload", Arc::new(values) as ArrayRef)]).unwrap();
        let file = write_parquet(&batch, 1000);
        let source = ParquetDataSource::new(file.path()).unwrap();

        assert_eq!(cell_bytes(&source, 99, 0), None);
        assert_eq!(cell_bytes(&source, 0, 99), None);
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

        assert_eq!(source.get_row(0).unwrap()[0].to_string(), "01020304");
        assert_eq!(source.get_row(1).unwrap()[0].to_string(), "0506");
        assert_eq!(source.get_row(2).unwrap()[0].to_string(), "01020304");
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
        assert_eq!(source.get_row(0), Some(&vec![1i32.into(), "Alice".into()]));
        assert_eq!(source.get_row(1), Some(&vec![2i32.into(), CellValue::Empty]));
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
        assert_eq!(source.get_row(0).unwrap()[0], "<decode error>".into());
        assert_eq!(source.get_row(9).unwrap()[0], "<decode error>".into());
    }

    #[test]
    fn test_decode_error_rows_retried_after_transient_failure() {
        let file = write_parquet(&people_batch(10), 1000);
        let good_bytes = std::fs::read(file.path()).unwrap();

        // Same corruption as above: data pages wrecked, footer intact
        let mut bad_bytes = good_bytes.clone();
        for byte in &mut bad_bytes[4..40] {
            *byte = 0;
        }

        let mut broken = NamedTempFile::new().unwrap();
        broken.write_all(&bad_bytes).unwrap();
        broken.flush().unwrap();

        let mut source = ParquetDataSource::new(broken.path()).unwrap();
        assert_eq!(source.get_row(0).unwrap()[0], "<decode error>".into());

        // The error was transient: the file heals in place (same footer)
        let mut restored = broken.reopen().unwrap();
        restored.write_all(&good_bytes).unwrap();
        restored.flush().unwrap();

        // A request touching the placeholder rows must decode again...
        assert!(source.ensure_rows_loaded(0, 10));
        assert_eq!(source.get_row(0).unwrap()[0], "Name0".into());
        assert_eq!(source.get_row(9).unwrap()[0], "Name9".into());

        // ...and once healed the range is served from cache again
        assert!(!source.ensure_rows_loaded(0, 10));
    }

    #[test]
    fn test_permanent_corruption_retry_is_rate_limited() {
        let file = write_parquet(&people_batch(10), 1000);
        let mut bytes = std::fs::read(file.path()).unwrap();
        for byte in &mut bytes[4..40] {
            *byte = 0;
        }
        let mut broken = NamedTempFile::new().unwrap();
        broken.write_all(&bytes).unwrap();
        broken.flush().unwrap();

        let mut source = ParquetDataSource::new(broken.path()).unwrap();
        assert_eq!(source.get_row(0).unwrap()[0], "<decode error>".into());

        // The first touching request retries once...
        assert!(source.ensure_rows_loaded(0, 10));
        assert_eq!(source.get_row(0).unwrap()[0], "<decode error>".into());

        // ...but staying on the broken region serves cached placeholders
        // instead of re-decoding on every request
        assert!(!source.ensure_rows_loaded(0, 10));
        assert!(!source.ensure_rows_loaded(0, 10));
    }

    #[test]
    fn test_transient_error_heals_after_cooldown() {
        let file = write_parquet(&people_batch(10), 1000);
        let good_bytes = std::fs::read(file.path()).unwrap();
        let mut bad_bytes = good_bytes.clone();
        for byte in &mut bad_bytes[4..40] {
            *byte = 0;
        }
        let mut broken = NamedTempFile::new().unwrap();
        broken.write_all(&bad_bytes).unwrap();
        broken.flush().unwrap();

        let mut source = ParquetDataSource::new(broken.path()).unwrap();

        // A retry that fails again starts the cooldown
        assert!(source.ensure_rows_loaded(0, 10));
        assert!(!source.ensure_rows_loaded(0, 10));

        // The file heals; once the cooldown passes the next request
        // decodes again even though the viewport never left the region
        let mut restored = broken.reopen().unwrap();
        restored.write_all(&good_bytes).unwrap();
        restored.flush().unwrap();
        source.last_failed_retry = Some(Instant::now() - FAILED_RETRY_COOLDOWN);

        assert!(source.ensure_rows_loaded(0, 10));
        assert_eq!(source.get_row(0).unwrap()[0], "Name0".into());
        assert!(!source.ensure_rows_loaded(0, 10));
    }

    #[test]
    fn test_failed_rows_do_not_block_requests_elsewhere() {
        // 4 row groups of 50; wreck only the first data page so groups
        // past the sample window stay decodable
        let file = write_parquet(&people_batch(200), 50);
        let good_bytes = std::fs::read(file.path()).unwrap();
        let mut bad_bytes = good_bytes.clone();
        for byte in &mut bad_bytes[4..40] {
            *byte = 0;
        }
        let mut broken = NamedTempFile::new().unwrap();
        broken.write_all(&bad_bytes).unwrap();
        broken.flush().unwrap();

        let mut source = ParquetDataSource::new(broken.path()).unwrap();
        assert_eq!(source.get_row(0).unwrap()[0], "<decode error>".into());

        // A request past the failed range extends the cache normally —
        // no forced reload, and the healthy rows come through
        assert!(source.ensure_rows_loaded(150, 160));
        assert_eq!(source.get_row(150).unwrap()[0], "Name150".into());
        assert_eq!(source.get_row(0).unwrap()[0], "<decode error>".into());
        assert!(!source.ensure_rows_loaded(150, 160));

        // Back on the failed range after the error healed: one retry
        // recovers the whole window
        let mut restored = broken.reopen().unwrap();
        restored.write_all(&good_bytes).unwrap();
        restored.flush().unwrap();

        assert!(source.ensure_rows_loaded(0, 10));
        assert_eq!(source.get_row(0).unwrap()[0], "Name0".into());
        assert_eq!(source.get_row(150).unwrap()[0], "Name150".into());
        assert!(source.failed_rows.is_none());
    }

    #[test]
    fn test_failed_rows_trimmed_to_cache_window() {
        let file = write_parquet(&people_batch(200), 50);
        let mut source = ParquetDataSource::new(file.path()).unwrap();
        source.load_window(50, 150).unwrap();

        // Only the part still inside the cache window needs tracking
        source.failed_rows = Some(0..60);
        source.clamp_failed_to_cache();
        assert_eq!(source.failed_rows, Some(50..60));

        // Fully evicted ranges drop out entirely
        source.failed_rows = Some(0..40);
        source.clamp_failed_to_cache();
        assert_eq!(source.failed_rows, None);
    }

}

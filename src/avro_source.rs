use crate::cell::{error_row, CellBytes, CellValue, Row};
use crate::columns::SAMPLE_ROWS;
use crate::data_source::{CellContent, CellExtent, CellReader, DataSource};
use crate::row_cache::{RowCache, READ_AHEAD_ROWS};
use apache_avro::types::Value;
use apache_avro::{BlockPosition, Reader};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Maximum rows to keep in the sliding cache.
const MAX_CACHE_ROWS: usize = 50_000;

pub struct AvroDataSource {
    /// Kept so a cell read can open its own reader instead of moving this one.
    path: PathBuf,
    /// Reader kept alive for forward reads and block-level seeking.
    reader: Reader<'static, BufReader<File>>,
    headers: Vec<String>,
    /// Block positions accumulated during reads, enabling seeking to any visited block.
    block_index: Vec<BlockPosition>,
    /// Cached sum of all block message_counts — updated whenever block_index grows.
    total_indexed_rows: usize,
    cache: RowCache,
    /// Global row index the reader will yield next.
    reader_position: usize,
    eof_reached: bool,
}

impl AvroDataSource {
    pub fn new(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let file = File::open(path)?;
        let mut reader = Reader::new(BufReader::new(file))?;

        let headers = extract_headers_from_schema(reader.writer_schema());

        let mut rows = Vec::new();
        let mut eof_reached = false;
        let mut block_index = Vec::new();
        let mut total_indexed_rows = 0usize;

        for _ in 0..SAMPLE_ROWS {
            match reader.next() {
                Some(Ok(value)) => {
                    track_new_block(&reader, &mut block_index, &mut total_indexed_rows);
                    rows.push(avro_value_to_row(&value, &headers));
                }
                // As in read_forward: a record that will not decode keeps its
                // place. Refusing to open the file over it would hide every
                // intact record behind one bad one, and which records fall in
                // the opening sample is an accident of where the damage is
                Some(Err(e)) => {
                    tracing::warn!(%e, position = rows.len(), "undecodable avro record, showing an error row");
                    rows.push(error_row(headers.len()));
                }
                None => {
                    eof_reached = true;
                    break;
                }
            }
        }

        let reader_position = rows.len();

        tracing::debug!(
            reader_position,
            blocks = block_index.len(),
            total_indexed_rows,
            eof_reached,
            "AvroDataSource::new complete"
        );

        let mut cache = RowCache::new();
        cache.replace(0, rows);

        Ok(Self {
            path: path.to_path_buf(),
            reader,
            headers,
            block_index,
            total_indexed_rows,
            cache,
            reader_position,
            eof_reached,
        })
    }

    /// Total rows discovered across all indexed blocks (cached).
    fn total_indexed_rows(&self) -> usize {
        self.total_indexed_rows
    }

    /// Find which block contains the given global row index.
    /// Returns `(block_index, rows_to_skip_within_block)`.
    fn find_block_for_row(&self, row: usize) -> Option<(usize, usize)> {
        let mut cumulative = 0;
        for (i, block) in self.block_index.iter().enumerate() {
            if row < cumulative + block.message_count {
                return Some((i, row - cumulative));
            }
            cumulative += block.message_count;
        }
        None
    }

    /// Read up to `count` rows forward from the current reader position into the cache.
    ///
    /// Does NOT evict — the caller is responsible for shrinking the cache
    /// afterward, because only the caller knows which rows the user is viewing.
    fn read_forward(&mut self, count: usize) -> bool {
        let start = Instant::now();
        let initial_len = self.cache.len();
        let target = initial_len + count;
        let mut loaded = false;

        // NOTE: The avro decoder materializes every field value, including large
        // byte arrays, into memory before we can inspect it. For rows with
        // multi-megabyte blob columns this is the dominant cost — the bytes are
        // allocated, we read only their length, then they are dropped.
        // A future optimisation would be a schema-aware decoder that skips
        // unneeded fields at the binary level.
        while self.cache.len() < target {
            match self.reader.next() {
                Some(Ok(value)) => {
                    track_new_block(&self.reader, &mut self.block_index, &mut self.total_indexed_rows);
                    self.reader_position += 1;
                    self.cache.push(avro_value_to_row(&value, &self.headers));
                    loaded = true;
                }
                Some(Err(e)) => {
                    // The record counts toward the block's message count and
                    // toward every seek that skips over it, so it has to take
                    // up a row here too — dropping it would shift every row
                    // below and make row indexes disagree with the file
                    tracing::warn!(%e, position = self.reader_position, "undecodable avro record, showing an error row");
                    self.reader_position += 1;
                    self.cache.push(error_row(self.headers.len()));
                    loaded = true;
                }
                None => {
                    self.eof_reached = true;
                    break;
                }
            }
        }

        let rows_read = self.cache.len() - initial_len;
        tracing::debug!(
            rows_read,
            cache_start = self.cache.start(),
            cache_len = self.cache.len(),
            reader_pos = self.reader_position,
            elapsed_ms = start.elapsed().as_millis() as u64,
            "read_forward"
        );

        loaded
    }

    /// Seek to the block containing `from` and load rows into the cache.
    /// Tries to preserve existing cached rows when the target is nearby.
    fn load_window(&mut self, from: usize, up_to: usize) -> bool {
        if self.eof_reached && from >= self.total_indexed_rows() {
            return false;
        }

        let start = Instant::now();

        // If `from` is just below the current cache, seek and prepend
        // rather than throwing everything away
        if from < self.cache.start() && self.cache.start().saturating_sub(from) <= READ_AHEAD_ROWS {
            if let Some((block_idx, skip)) = self.find_block_for_row(from) {
                let offset = self.block_index[block_idx].offset;
                tracing::debug!(from, block_idx, skip, offset, "load_window: prepending backward");
                if self.reader.seek_to_block(offset).is_ok() {
                    for _ in 0..skip {
                        match self.reader.next() {
                            Some(_) => {
                                track_new_block(&self.reader, &mut self.block_index, &mut self.total_indexed_rows);
                            }
                            None => return false,
                        }
                    }
                    // Read the gap between `from` and the cache start
                    let gap = self.cache.start() - from;
                    let mut prepend = Vec::with_capacity(gap);
                    for _ in 0..gap {
                        match self.reader.next() {
                            Some(Ok(value)) => {
                                track_new_block(&self.reader, &mut self.block_index, &mut self.total_indexed_rows);
                                prepend.push(avro_value_to_row(&value, &self.headers));
                            }
                            // Keeps its place, as in read_forward
                            Some(Err(_)) => prepend.push(error_row(self.headers.len())),
                            None => break,
                        }
                    }
                    // A partial gap read would leave a hole in the window;
                    // fall through to the full reload instead
                    if prepend.len() == gap {
                        self.cache.prepend(from, prepend);
                        // The reader physically sits at the old cache start
                        // after the gap read; seek it back to the cache end
                        // so future forward reads append the right rows
                        self.reader_position = from + gap;
                        self.reposition_reader();
                        return true;
                    }
                }
            }
        }

        // General case: seek to the block and reload
        if let Some((block_idx, skip)) = self.find_block_for_row(from) {
            let offset = self.block_index[block_idx].offset;
            tracing::debug!(from, up_to, block_idx, skip, offset, "load_window: full reload");
            if self.reader.seek_to_block(offset).is_err() {
                return false;
            }
            for _ in 0..skip {
                match self.reader.next() {
                    Some(_) => {
                        track_new_block(&self.reader, &mut self.block_index, &mut self.total_indexed_rows);
                    }
                    None => return false,
                }
            }
            self.reader_position = from;
            self.cache.replace(from, Vec::new());
            let read_count = (up_to.saturating_sub(from)).max(READ_AHEAD_ROWS);
            return self.read_forward(read_count);
        }

        // `from` is beyond all known blocks — scan forward to discover new blocks
        if self.eof_reached {
            return false;
        }

        let skip_count = from.saturating_sub(self.reader_position);
        tracing::debug!(from, skip_count, "load_window: scanning forward past unknown blocks");
        while self.reader_position < from {
            match self.reader.next() {
                Some(Ok(_)) => {
                    track_new_block(&self.reader, &mut self.block_index, &mut self.total_indexed_rows);
                    self.reader_position += 1;
                }
                Some(Err(_)) => {
                    self.reader_position += 1;
                }
                None => {
                    self.eof_reached = true;
                    return false;
                }
            }
        }

        self.cache.replace(from, Vec::new());
        let read_count = (up_to.saturating_sub(from)).max(READ_AHEAD_ROWS);
        self.read_forward(read_count)
    }

    /// Seek the reader to the cache end by seeking to the containing block
    /// and skipping within it, so forward reads continue from there.
    fn reposition_reader(&mut self) {
        let target = self.cache.end();
        if self.reader_position == target {
            return;
        }
        if let Some((block_idx, skip)) = self.find_block_for_row(target) {
            let offset = self.block_index[block_idx].offset;
            if self.reader.seek_to_block(offset).is_ok() {
                for _ in 0..skip {
                    if self.reader.next().is_none() {
                        break;
                    }
                }
                self.reader_position = target;
            }
        }
    }

}

/// Append the reader's current block to the index if it's a new one.
/// Blocks are only ever discovered in file order, so a block at or before
/// the last indexed offset is a revisit after a backward seek — appending
/// it again would corrupt the index ordering and double-count its rows.
fn track_new_block<R: std::io::Read + std::io::Seek>(
    reader: &Reader<R>,
    block_index: &mut Vec<BlockPosition>,
    total_indexed_rows: &mut usize,
) {
    if let Some(pos) = reader.current_block()
        && block_index.last().is_none_or(|last| pos.offset > last.offset)
    {
        *total_indexed_rows += pos.message_count;
        block_index.push(pos);
    }
}

/// Extract field names from the Avro schema to use as table headers
fn extract_headers_from_schema(schema: &apache_avro::Schema) -> Vec<String> {
    match schema {
        apache_avro::Schema::Record(record) => {
            record.fields.iter().map(|f| f.name.clone()).collect()
        }
        _ => vec!["value".to_string()],
    }
}

/// Convert an Avro Value to a row of cells
fn avro_value_to_row(value: &Value, headers: &[String]) -> Row {
    match value {
        Value::Record(fields) => {
            // Fields come as (name, value) pairs; we need to match them to header order
            let field_map: std::collections::HashMap<&str, &Value> =
                fields.iter().map(|(k, v)| (k.as_str(), v)).collect();

            headers
                .iter()
                .map(|h| {
                    field_map
                        .get(h.as_str())
                        .map(|v| avro_value_to_cell(v))
                        .unwrap_or(CellValue::Empty)
                })
                .collect()
        }
        _ => vec![avro_value_to_cell(value)],
    }
}

/// The content of a record's binary field, if that is what it holds.
///
/// Takes the record by value so the blob moves out of it: a decoded value is
/// already a full copy of the bytes, and copying it again to hand it over
/// would double the cost of the largest thing the app ever reads.
fn field_bytes(record: Value, field: &str) -> Option<Vec<u8>> {
    let value = match record {
        Value::Record(fields) => fields
            .into_iter()
            .find(|(name, _)| name == field)
            .map(|(_, value)| value)?,
        // A non-record file has a single unnamed column
        other => other,
    };
    binary_bytes(value)
}

fn binary_bytes(value: Value) -> Option<Vec<u8>> {
    match value {
        Value::Bytes(bytes) | Value::Fixed(_, bytes) => Some(bytes),
        // Nullable fields arrive wrapped in their union
        Value::Union(_, inner) => binary_bytes(*inner),
        _ => None,
    }
}

/// Convert an Avro Value to a cell, keeping typed values typed. Types
/// without a dedicated cell shape yet (timestamps, decimals, nested
/// structures) become their display text.
fn avro_value_to_cell(value: &Value) -> CellValue {
    match value {
        Value::Null => CellValue::Empty,
        Value::Boolean(b) => b.to_string().into(),
        Value::Int(i) => (*i).into(),
        Value::Long(l) => (*l).into(),
        Value::Float(f) => (*f).into(),
        Value::Double(d) => (*d).into(),
        Value::Bytes(b) => CellValue::Bytes(CellBytes::from(b.as_slice())),
        // From the borrowed str: cloning the String first would copy the
        // text once to build it and again to share it
        Value::String(s) => s.as_str().into(),
        Value::Fixed(_, b) => CellValue::Bytes(CellBytes::from(b.as_slice())),
        Value::Enum(_, s) => s.as_str().into(),
        Value::Union(_, inner) => avro_value_to_cell(inner),
        Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(avro_value_display).collect();
            format!("[{}]", items.join(", ")).into()
        }
        Value::Map(map) => {
            let items: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", k, avro_value_display(v)))
                .collect();
            format!("{{{}}}", items.join(", ")).into()
        }
        Value::Record(fields) => {
            let items: Vec<String> = fields
                .iter()
                .map(|(k, v)| format!("{}: {}", k, avro_value_display(v)))
                .collect();
            format!("{{{}}}", items.join(", ")).into()
        }
        Value::Date(d) => format!("date({})", d).into(),
        Value::Decimal(d) => format!("{:?}", d).into(),
        Value::TimeMillis(t) => format!("time({}ms)", t).into(),
        Value::TimeMicros(t) => format!("time({}µs)", t).into(),
        Value::TimestampMillis(t) => format!("ts({}ms)", t).into(),
        Value::TimestampMicros(t) => format!("ts({}µs)", t).into(),
        Value::TimestampNanos(t) => format!("ts({}ns)", t).into(),
        Value::LocalTimestampMillis(t) => format!("local_ts({}ms)", t).into(),
        Value::LocalTimestampMicros(t) => format!("local_ts({}µs)", t).into(),
        Value::LocalTimestampNanos(t) => format!("local_ts({}ns)", t).into(),
        Value::Duration(d) => format!("{:?}", d).into(),
        Value::Uuid(u) => u.to_string().into(),
        Value::BigDecimal(d) => d.to_string().into(),
    }
}

/// Display text of a value nested inside an array, map, or record.
fn avro_value_display(value: &Value) -> String {
    avro_value_to_cell(value).to_string()
}

impl DataSource for AvroDataSource {
    fn headers(&self) -> &[String] {
        &self.headers
    }

    fn get_row(&self, index: usize) -> Option<&Row> {
        self.cache.get(index)
    }

    fn known_row_count(&self) -> usize {
        self.total_indexed_rows()
    }

    fn is_eof(&self) -> bool {
        self.eof_reached
    }

    fn ensure_rows_loaded(&mut self, from: usize, up_to: usize) -> bool {
        // Once at EOF the total is final, so a request past it is satisfied
        // by the cached tail — callers routinely ask beyond the end
        let up_to = if self.eof_reached {
            up_to.min(self.total_indexed_rows)
        } else {
            up_to
        };

        if self.cache.covers(from, up_to) {
            return false;
        }

        let cache_end = self.cache.end();
        tracing::debug!(
            from,
            up_to,
            cache_start = self.cache.start(),
            cache_end,
            reader_pos = self.reader_position,
            "ensure_rows_loaded: cache miss"
        );

        // Can extend forward from current cache
        if from >= self.cache.start() && from <= cache_end && self.reader_position == cache_end {
            let read_count = (up_to.saturating_sub(cache_end)).max(READ_AHEAD_ROWS);
            tracing::debug!(read_count, "ensure_rows_loaded: extending forward");
            let result = self.read_forward(read_count);
            self.cache.evict_to_limit(MAX_CACHE_ROWS, from);
            return result;
        }

        // Need to seek to a different position
        tracing::debug!("ensure_rows_loaded: seeking via load_window");
        let result = self.load_window(from, up_to);
        self.cache.evict_to_limit(MAX_CACHE_ROWS, from);
        result
    }

    fn cell_reader(&self, row: usize, column: usize) -> Option<Box<dyn CellReader>> {
        let (block, skip) = self.find_block_for_row(row)?;
        Some(Box::new(AvroCellReader {
            path: self.path.clone(),
            block_offset: self.block_index[block].offset,
            skip,
            field: self.headers.get(column)?.clone(),
        }))
    }
}

/// Re-reads one record to take a binary field's content from it.
///
/// Opens the file again rather than borrowing the source's reader: that
/// reader is a single cursor the table's own loading depends on, and moving
/// it here would mean seeking it back afterwards — decoding the whole block
/// a second time, every blob in it included.
struct AvroCellReader {
    path: PathBuf,
    block_offset: u64,
    /// Records to decode past the start of the block to reach the row.
    skip: usize,
    field: String,
}

impl CellReader for AvroCellReader {
    fn read(self: Box<Self>, extent: CellExtent) -> Option<CellContent> {
        let file = File::open(&self.path).ok()?;
        let mut reader = Reader::new(BufReader::new(file)).ok()?;
        reader.seek_to_block(self.block_offset).ok()?;
        for _ in 0..self.skip {
            // A record that fails to decode still occupies its position, so
            // skipping counts it like any other
            let _skipped = reader.next()?;
        }
        let record = reader.next()?.ok()?;
        field_bytes(record, &self.field).map(|bytes| CellContent::from_vec(bytes, extent))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apache_avro::types::Record;
    use apache_avro::{Schema, Writer};
    use std::io::{Seek, SeekFrom, Write};
    use tempfile::NamedTempFile;

    fn create_test_avro(schema_json: &str, records: Vec<Vec<(&str, Value)>>) -> NamedTempFile {
        create_test_avro_blocks(schema_json, records, usize::MAX)
    }

    /// Create an Avro file flushing a new block every `block_size` records.
    fn create_test_avro_blocks(
        schema_json: &str,
        records: Vec<Vec<(&str, Value)>>,
        block_size: usize,
    ) -> NamedTempFile {
        let schema = Schema::parse_str(schema_json).unwrap();
        let mut file = NamedTempFile::new().unwrap();

        {
            let mut writer = Writer::new(&schema, &mut file).unwrap();
            for (i, fields) in records.into_iter().enumerate() {
                let mut record = Record::new(&schema).unwrap();
                for (name, value) in fields {
                    record.put(name, value);
                }
                writer.append_value(record).unwrap();
                if (i + 1) % block_size == 0 {
                    writer.flush().unwrap();
                }
            }
            writer.flush().unwrap();
        }

        file.flush().unwrap();
        file
    }

    const SIMPLE_SCHEMA: &str = r#"
    {
        "type": "record",
        "name": "TestRecord",
        "fields": [
            {"name": "name", "type": "string"},
            {"name": "age", "type": "int"},
            {"name": "city", "type": "string"}
        ]
    }
    "#;

    #[test]
    fn test_headers_extracted() {
        let file = create_test_avro(
            SIMPLE_SCHEMA,
            vec![vec![
                ("name", Value::String("Alice".to_string())),
                ("age", Value::Int(30)),
                ("city", Value::String("NYC".to_string())),
            ]],
        );
        let source = AvroDataSource::new(file.path()).unwrap();

        assert_eq!(source.headers(), &["name", "age", "city"]);
    }

    #[test]
    fn test_rows_loaded_on_creation() {
        let file = create_test_avro(
            SIMPLE_SCHEMA,
            vec![
                vec![
                    ("name", Value::String("Alice".to_string())),
                    ("age", Value::Int(30)),
                    ("city", Value::String("NYC".to_string())),
                ],
                vec![
                    ("name", Value::String("Bob".to_string())),
                    ("age", Value::Int(25)),
                    ("city", Value::String("LA".to_string())),
                ],
            ],
        );
        let source = AvroDataSource::new(file.path()).unwrap();

        assert_eq!(source.known_row_count(), 2);
        assert_eq!(
            source.get_row(0),
            Some(&vec!["Alice".into(), 30i32.into(), "NYC".into()])
        );
        assert_eq!(
            source.get_row(1),
            Some(&vec!["Bob".into(), 25i32.into(), "LA".into()])
        );
    }

    #[test]
    fn test_eof_detected_for_small_file() {
        let file = create_test_avro(
            SIMPLE_SCHEMA,
            vec![vec![
                ("name", Value::String("Test".to_string())),
                ("age", Value::Int(1)),
                ("city", Value::String("X".to_string())),
            ]],
        );
        let source = AvroDataSource::new(file.path()).unwrap();

        assert!(source.is_eof());
    }

    #[test]
    fn test_eof_not_reached_for_large_file() {
        let records: Vec<Vec<(&str, Value)>> = (0..150)
            .map(|i| {
                vec![
                    ("name", Value::String(format!("Name{}", i))),
                    ("age", Value::Int(i)),
                    ("city", Value::String(format!("City{}", i))),
                ]
            })
            .collect();

        // 50 per block → 3 blocks; after reading SAMPLE_ROWS (100) we know 2 blocks
        let file = create_test_avro_blocks(SIMPLE_SCHEMA, records, 50);
        let source = AvroDataSource::new(file.path()).unwrap();

        assert_eq!(source.known_row_count(), SAMPLE_ROWS);
        assert!(!source.is_eof());
    }

    #[test]
    fn test_progressive_loading() {
        let records: Vec<Vec<(&str, Value)>> = (0..200)
            .map(|i| {
                vec![
                    ("name", Value::String(format!("Name{}", i))),
                    ("age", Value::Int(i)),
                    ("city", Value::String(format!("City{}", i))),
                ]
            })
            .collect();

        // 50 per block → 4 blocks; SAMPLE_ROWS (100) reads blocks 0 and 1
        let file = create_test_avro_blocks(SIMPLE_SCHEMA, records, 50);
        let mut source = AvroDataSource::new(file.path()).unwrap();

        assert_eq!(source.known_row_count(), SAMPLE_ROWS);
        assert!(!source.is_eof());

        let loaded = source.ensure_rows_loaded(0, 200);
        assert!(loaded);
        assert_eq!(source.known_row_count(), 200);
        assert!(source.is_eof());
    }

    #[test]
    fn test_seek_backward() {
        let records: Vec<Vec<(&str, Value)>> = (0..200)
            .map(|i| {
                vec![
                    ("name", Value::String(format!("Name{}", i))),
                    ("age", Value::Int(i)),
                    ("city", Value::String(format!("City{}", i))),
                ]
            })
            .collect();

        // 50 per block → 4 blocks
        let file = create_test_avro_blocks(SIMPLE_SCHEMA, records, 50);
        let mut source = AvroDataSource::new(file.path()).unwrap();

        // Read everything forward
        source.ensure_rows_loaded(0, 200);
        assert!(source.is_eof());

        // Verify a late row
        let row = source.get_row(180).unwrap();
        assert_eq!(row[0], "Name180".into());

        // Seek backward to the beginning
        source.ensure_rows_loaded(0, 50);
        let row = source.get_row(0).unwrap();
        assert_eq!(row[0], "Name0".into());
        let row = source.get_row(10).unwrap();
        assert_eq!(row[0], "Name10".into());

        // Seek to a middle block
        source.ensure_rows_loaded(75, 125);
        let row = source.get_row(75).unwrap();
        assert_eq!(row[0], "Name75".into());
        let row = source.get_row(99).unwrap();
        assert_eq!(row[0], "Name99".into());
    }

    #[test]
    fn test_forward_read_after_backward_prepend() {
        let records: Vec<Vec<(&str, Value)>> = (0..25_000)
            .map(|i| {
                vec![
                    ("name", Value::String(format!("Name{}", i))),
                    ("age", Value::Int(i)),
                    ("city", Value::String(format!("City{}", i))),
                ]
            })
            .collect();
        let file = create_test_avro_blocks(SIMPLE_SCHEMA, records, 100);
        let mut source = AvroDataSource::new(file.path()).unwrap();

        // Jump deep into the file; the read-ahead caches ~[12_000, 22_000)
        source.ensure_rows_loaded(12_000, 12_050);
        assert_eq!(source.get_row(12_000).unwrap()[0], "Name12000".into());
        assert!(!source.is_eof());

        // Step just above the cache start: the gap is prepended and the
        // reader is left at the old cache start, not the cache end
        source.ensure_rows_loaded(11_950, 12_000);
        assert_eq!(source.get_row(11_950).unwrap()[0], "Name11950".into());

        // Growing the window forward now must continue with the rows after
        // the cache end — not re-read from the reader's physical position
        source.ensure_rows_loaded(11_950, 22_050);
        assert_eq!(source.get_row(22_000).unwrap()[0], "Name22000".into());
        assert_eq!(source.get_row(22_049).unwrap()[0], "Name22049".into());
    }

    #[test]
    fn test_get_row_out_of_bounds() {
        let file = create_test_avro(
            SIMPLE_SCHEMA,
            vec![vec![
                ("name", Value::String("Test".to_string())),
                ("age", Value::Int(1)),
                ("city", Value::String("X".to_string())),
            ]],
        );
        let source = AvroDataSource::new(file.path()).unwrap();

        assert!(source.get_row(0).is_some());
        assert!(source.get_row(1).is_none());
        assert!(source.get_row(100).is_none());
    }

    #[test]
    fn test_nullable_fields() {
        let schema = r#"
        {
            "type": "record",
            "name": "TestRecord",
            "fields": [
                {"name": "id", "type": "int"},
                {"name": "optional_name", "type": ["null", "string"]}
            ]
        }
        "#;

        let file = create_test_avro(
            schema,
            vec![
                vec![
                    ("id", Value::Int(1)),
                    (
                        "optional_name",
                        Value::Union(1, Box::new(Value::String("Alice".to_string()))),
                    ),
                ],
                vec![
                    ("id", Value::Int(2)),
                    ("optional_name", Value::Union(0, Box::new(Value::Null))),
                ],
            ],
        );

        let source = AvroDataSource::new(file.path()).unwrap();

        assert_eq!(source.headers(), &["id", "optional_name"]);
        assert_eq!(
            source.get_row(0),
            Some(&vec![1i32.into(), "Alice".into()])
        );
        assert_eq!(source.get_row(1), Some(&vec![2i32.into(), CellValue::Empty]));
    }

    #[test]
    fn test_file_not_found() {
        let result = AvroDataSource::new(Path::new("/nonexistent/path.avro"));
        assert!(result.is_err());
    }

    #[test]
    fn test_various_data_types() {
        let schema = r#"
        {
            "type": "record",
            "name": "TypesRecord",
            "fields": [
                {"name": "bool_field", "type": "boolean"},
                {"name": "long_field", "type": "long"},
                {"name": "float_field", "type": "float"},
                {"name": "double_field", "type": "double"},
                {"name": "bytes_field", "type": "bytes"}
            ]
        }
        "#;

        let file = create_test_avro(
            schema,
            vec![vec![
                ("bool_field", Value::Boolean(true)),
                ("long_field", Value::Long(9999999999i64)),
                // Widened to f64 this would render as 0.10000000149011612
                ("float_field", Value::Float(0.1f32)),
                // A value needing full f64 precision, so a formatter that
                // loses digits (e.g. via f32) fails this test
                ("double_field", Value::Double(0.1234567890123456)),
                ("bytes_field", Value::Bytes(vec![1, 2, 3, 4])),
            ]],
        );

        let source = AvroDataSource::new(file.path()).unwrap();
        let row = source.get_row(0).unwrap();

        assert_eq!(row[0], "true".into());
        assert_eq!(row[1], 9999999999i64.into());
        assert_eq!(row[2], 0.1f32.into());
        assert_eq!(row[2].to_string(), "0.1");
        assert_eq!(row[3], 0.1234567890123456f64.into());
        assert_eq!(row[4], CellValue::Bytes(CellBytes::Inline(vec![1, 2, 3, 4])));
        assert_eq!(row[4].to_string(), "01020304");
    }

    /// The content a detail window would read for one cell.
    fn cell_bytes(source: &AvroDataSource, row: usize, column: usize) -> Option<Vec<u8>> {
        source
            .cell_reader(row, column)
            .and_then(|reader| reader.read(CellExtent::Whole))
            .map(|content| content.bytes)
    }

    /// A `name`/`payload` file whose blobs are past the size-hint threshold,
    /// one row per block so reads have to seek.
    fn blob_file(count: usize) -> NamedTempFile {
        let schema = r#"
        {
            "type": "record",
            "name": "Blob",
            "fields": [
                {"name": "name", "type": "string"},
                {"name": "payload", "type": "bytes"}
            ]
        }
        "#;
        let records: Vec<Vec<(&str, Value)>> = (0..count)
            .map(|i| {
                vec![
                    ("name", Value::String(format!("Name{}", i))),
                    ("payload", Value::Bytes(vec![i as u8; 40])),
                ]
            })
            .collect();
        create_test_avro_blocks(schema, records, 1)
    }

    #[test]
    fn test_cell_bytes_reads_a_blob_the_cache_dropped() {
        let file = blob_file(4);
        let source = AvroDataSource::new(file.path()).unwrap();

        // The row itself knows only the size
        assert_eq!(source.get_row(2).unwrap()[1].to_string(), "<40 bytes>");
        assert_eq!(cell_bytes(&source, 2, 1), Some(vec![2u8; 40]));
        assert_eq!(cell_bytes(&source, 0, 1), Some(vec![0u8; 40]));
    }

    #[test]
    fn test_rows_still_read_correctly_after_a_cell_read() {
        // The read seeks the reader away mid-file; rows served afterwards
        // must still be the rows they claim to be
        let file = blob_file(6);
        let mut source = AvroDataSource::new(file.path()).unwrap();

        assert_eq!(cell_bytes(&source, 4, 1), Some(vec![4u8; 40]));

        source.ensure_rows_loaded(0, 6);
        for row in 0..6 {
            assert_eq!(
                source.get_row(row).unwrap()[0].to_string(),
                format!("Name{}", row)
            );
        }
    }

    #[test]
    fn test_cell_bytes_of_a_non_binary_field_is_none() {
        let file = blob_file(2);
        let source = AvroDataSource::new(file.path()).unwrap();

        assert_eq!(cell_bytes(&source, 0, 0), None);
    }

    #[test]
    fn test_cell_bytes_out_of_range_is_none() {
        let file = blob_file(2);
        let source = AvroDataSource::new(file.path()).unwrap();

        assert_eq!(cell_bytes(&source, 99, 1), None);
        assert_eq!(cell_bytes(&source, 0, 99), None);
    }

    const DAMAGED_BLOCK_SIZE: usize = 10;

    /// A blob file damaged at seven tenths in: past the rows read at open,
    /// so the damage is met while scrolling.
    fn damaged_blob_file() -> NamedTempFile {
        damaged_blob_file_at(7)
    }

    /// A blob file with one block damaged: its records no longer decode,
    /// while the block header still promises them. `tenths` says how far
    /// into the file the damage falls, which decides whether the opening
    /// sample runs into it — and whether it lands on record framing at all,
    /// since bytes overwritten inside a blob's payload still decode.
    fn damaged_blob_file_at(tenths: u64) -> NamedTempFile {
        let schema = r#"
        {
            "type": "record",
            "name": "Blob",
            "fields": [
                {"name": "name", "type": "string"},
                {"name": "payload", "type": "bytes"}
            ]
        }
        "#;
        let records: Vec<Vec<(&str, Value)>> = (0..150)
            .map(|i| {
                vec![
                    ("name", Value::String(format!("Name{}", i))),
                    ("payload", Value::Bytes(vec![i as u8; 40])),
                ]
            })
            .collect();
        let mut file = create_test_avro_blocks(schema, records, DAMAGED_BLOCK_SIZE);

        let length = file.as_file().metadata().unwrap().len();
        let handle = file.as_file_mut();
        handle.seek(SeekFrom::Start(length * tenths / 10)).unwrap();
        handle.write_all(&[0xff; 8]).unwrap();
        handle.flush().unwrap();
        file
    }

    /// First row the source could not decode.
    fn first_damaged_row(source: &AvroDataSource) -> usize {
        (0..source.known_row_count())
            .find(|&row| {
                source
                    .get_row(row)
                    .is_some_and(|cells| cells[0].to_string() == "<decode error>")
            })
            .expect("the file was supposed to be damaged")
    }

    #[test]
    fn test_damage_in_the_opening_sample_still_opens_the_file() {
        // Four tenths in, which is inside the rows the open decodes eagerly.
        // Refusing to open here would hide every intact record in the file
        // behind one bad one, and where the damage falls is an accident
        let file = damaged_blob_file_at(4);
        let source = AvroDataSource::new(file.path()).expect("the file must still open");

        assert!(first_damaged_row(&source) < SAMPLE_ROWS);
        // Everything the sample read before the damage is intact
        assert_eq!(source.get_row(0).unwrap()[0].to_string(), "Name0");
    }

    #[test]
    fn test_undecodable_records_keep_their_row_positions() {
        let file = damaged_blob_file();
        let mut source = AvroDataSource::new(file.path()).unwrap();
        source.ensure_rows_loaded(0, 200);
        let damaged = first_damaged_row(&source);

        // Rows before the damage are still the rows they claim to be
        for row in 0..damaged {
            assert_eq!(
                source.get_row(row).unwrap()[0].to_string(),
                format!("Name{}", row)
            );
        }
        // And the damaged records still occupy their rows rather than being
        // dropped, so the count stays a whole number of blocks
        assert!(source.known_row_count() > damaged);
        assert_eq!(source.known_row_count() % DAMAGED_BLOCK_SIZE, 0);
    }

    #[test]
    fn test_cell_reads_stay_aligned_with_row_indexes_after_damage() {
        // Finding a cell counts records in the file, while the row handed in
        // counts rows in the cache; a dropped record would make the two
        // diverge and quietly return a neighbouring row's content
        let file = damaged_blob_file();
        let mut source = AvroDataSource::new(file.path()).unwrap();
        source.ensure_rows_loaded(0, 200);

        let row = first_damaged_row(&source) - 5;
        assert_eq!(cell_bytes(&source, row, 1), Some(vec![row as u8; 40]));
    }

    #[test]
    fn test_a_cell_read_does_not_disturb_the_shared_reader() {
        // A cell read opens a reader of its own, so the one the table loads
        // through stays exactly where it was — whether the read succeeded,
        // failed on a damaged record, or was never possible at all
        let file = damaged_blob_file();
        let mut source = AvroDataSource::new(file.path()).unwrap();
        source.ensure_rows_loaded(0, 200);
        let damaged = first_damaged_row(&source);
        let position = source.reader_position;

        assert!(cell_bytes(&source, damaged - 1, 1).is_some());
        assert_eq!(cell_bytes(&source, damaged, 1), None);
        assert_eq!(cell_bytes(&source, 9_999, 1), None);

        assert_eq!(source.reader_position, position);
    }
}


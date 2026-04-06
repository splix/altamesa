use crate::columns::Columns;
use crate::data_source::DataSource;
use crate::data_view::DataView;
use apache_avro::types::Value;
use apache_avro::{BlockPosition, Reader};
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::time::Instant;

const SAMPLE_ROWS: usize = 100;
const MIN_COLUMN_WIDTH: f32 = 80.0;
const MAX_COLUMN_WIDTH: f32 = 500.0;
const CHAR_WIDTH: f32 = 8.0;

/// Read-ahead chunk: when loading, read at least this many rows
/// so the cache stays warm for nearby scrolling.
/// Note: for files with very small blocks (few rows per block) each row
/// incurs block-level overhead (decompression, sync marker check), so this
/// value trades startup latency for scroll smoothness.
const READ_AHEAD_ROWS: usize = 10_000;

/// Maximum rows to keep in the sliding cache.
const MAX_CACHE_ROWS: usize = 50_000;

pub struct AvroDataSource {
    /// Reader kept alive for forward reads and block-level seeking.
    reader: Reader<'static, BufReader<File>>,
    headers: Vec<String>,
    columns: Columns,
    /// Block positions accumulated during reads, enabling seeking to any visited block.
    block_index: Vec<BlockPosition>,
    /// Cached sum of all block message_counts — updated whenever block_index grows.
    total_indexed_rows: usize,
    /// Global row index of the first element in `rows`.
    cache_start: usize,
    /// Sliding window of decoded rows.
    rows: Vec<Vec<String>>,
    /// Global row index the reader will yield next.
    reader_position: usize,
    eof_reached: bool,
}

impl AvroDataSource {
    pub fn new(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let file = File::open(path)?;
        let mut reader = Reader::new(BufReader::new(file))?;

        let headers = extract_headers_from_schema(reader.writer_schema());

        let num_columns = headers.len();
        let mut max_widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();

        let mut rows = Vec::new();
        let mut eof_reached = false;
        let mut block_index = Vec::new();
        let mut total_indexed_rows = 0usize;

        for _ in 0..SAMPLE_ROWS {
            match reader.next() {
                Some(Ok(value)) => {
                    track_new_block(&reader, &mut block_index, &mut total_indexed_rows);
                    let row = avro_value_to_row(&value, &headers);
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

        let reader_position = rows.len();

        tracing::debug!(
            reader_position,
            blocks = block_index.len(),
            total_indexed_rows,
            eof_reached,
            "AvroDataSource::new complete"
        );

        Ok(Self {
            reader,
            headers,
            columns: Columns::new(column_widths),
            block_index,
            total_indexed_rows,
            cache_start: 0,
            rows,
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
    /// Does NOT evict — the caller is responsible for calling [`evict_if_needed`]
    /// afterward, because only the caller knows which rows the user is viewing.
    fn read_forward(&mut self, count: usize) -> bool {
        let start = Instant::now();
        let initial_len = self.rows.len();
        let target = initial_len + count;
        let mut loaded = false;

        // NOTE: The avro decoder materializes every field value, including large
        // byte arrays, into memory before we can inspect it. For rows with
        // multi-megabyte blob columns this is the dominant cost — the bytes are
        // allocated, we read only their length, then they are dropped.
        // A future optimisation would be a schema-aware decoder that skips
        // unneeded fields at the binary level.
        while self.rows.len() < target {
            match self.reader.next() {
                Some(Ok(value)) => {
                    track_new_block(&self.reader, &mut self.block_index, &mut self.total_indexed_rows);
                    self.reader_position += 1;
                    let row = avro_value_to_row(&value, &self.headers);
                    self.rows.push(row);
                    loaded = true;
                }
                Some(Err(_)) => {
                    self.reader_position += 1;
                    continue;
                }
                None => {
                    self.eof_reached = true;
                    break;
                }
            }
        }

        let rows_read = self.rows.len() - initial_len;
        tracing::debug!(
            rows_read,
            cache_start = self.cache_start,
            cache_len = self.rows.len(),
            reader_pos = self.reader_position,
            elapsed_ms = start.elapsed().as_millis() as u64,
            "read_forward"
        );

        loaded
    }

    /// Evict rows to keep the cache within MAX_CACHE_ROWS,
    /// but never evict `keep_from` or later rows.
    fn evict_if_needed(&mut self, keep_from: usize) {
        if self.rows.len() <= MAX_CACHE_ROWS {
            return;
        }
        // Only evict rows before the current view
        let safe_to_evict = keep_from.saturating_sub(self.cache_start);
        let need_to_evict = self.rows.len() - MAX_CACHE_ROWS;
        let evict = safe_to_evict.min(need_to_evict);
        if evict > 0 {
            self.rows.drain(..evict);
            self.cache_start += evict;
            tracing::debug!(evict, cache_start = self.cache_start, "evicted rows");
        }
    }

    /// Seek to the block containing `from` and load rows into the cache.
    /// Tries to preserve existing cached rows when the target is nearby.
    fn load_window(&mut self, from: usize, up_to: usize) -> bool {
        if self.eof_reached && from >= self.total_indexed_rows() {
            return false;
        }

        let start = Instant::now();
        let cache_end = self.cache_start + self.rows.len();

        // If `from` is just below the current cache, seek and prepend
        // rather than throwing everything away
        if from < self.cache_start && self.cache_start.saturating_sub(from) <= READ_AHEAD_ROWS {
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
                    // Read the gap between `from` and `cache_start`
                    let gap = self.cache_start - from;
                    let mut prepend = Vec::with_capacity(gap);
                    for _ in 0..gap {
                        match self.reader.next() {
                            Some(Ok(value)) => {
                                track_new_block(&self.reader, &mut self.block_index, &mut self.total_indexed_rows);
                                prepend.push(avro_value_to_row(&value, &self.headers));
                            }
                            Some(Err(_)) => {}
                            None => break,
                        }
                    }
                    if !prepend.is_empty() {
                        prepend.append(&mut self.rows);
                        self.rows = prepend;
                        self.cache_start = from;
                        // Reader is now at old cache_start; reposition to cache end
                        // so future forward reads work. Seek to last known position.
                        self.reader_position = self.cache_start + self.rows.len();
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
            self.rows.clear();
            self.cache_start = from;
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

        self.rows.clear();
        self.cache_start = from;
        let read_count = (up_to.saturating_sub(from)).max(READ_AHEAD_ROWS);
        self.read_forward(read_count)
    }

    /// Reposition the reader to `reader_position` by seeking to the
    /// containing block and skipping within it.
    fn reposition_reader(&mut self) {
        let target = self.cache_start + self.rows.len();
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
fn track_new_block<R: std::io::Read + std::io::Seek>(
    reader: &Reader<R>,
    block_index: &mut Vec<BlockPosition>,
    total_indexed_rows: &mut usize,
) {
    if let Some(pos) = reader.current_block() {
        if block_index.last().map_or(true, |last| last.offset != pos.offset) {
            *total_indexed_rows += pos.message_count;
            block_index.push(pos);
        }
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

/// Convert an Avro Value to a row of strings
fn avro_value_to_row(value: &Value, headers: &[String]) -> Vec<String> {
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
                        .map(|v| avro_value_to_string(v))
                        .unwrap_or_default()
                })
                .collect()
        }
        _ => vec![avro_value_to_string(value)],
    }
}

/// Convert an Avro Value to a display string
fn avro_value_to_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Boolean(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Long(l) => l.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Double(d) => d.to_string(),
        Value::Bytes(b) => format!("<{} bytes>", b.len()),
        Value::String(s) => s.clone(),
        Value::Fixed(_, b) => format!("<{} bytes>", b.len()),
        Value::Enum(_, s) => s.clone(),
        Value::Union(_, inner) => avro_value_to_string(inner),
        Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(avro_value_to_string).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Map(map) => {
            let items: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", k, avro_value_to_string(v)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
        Value::Record(fields) => {
            let items: Vec<String> = fields
                .iter()
                .map(|(k, v)| format!("{}: {}", k, avro_value_to_string(v)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
        Value::Date(d) => format!("date({})", d),
        Value::Decimal(d) => format!("{:?}", d),
        Value::TimeMillis(t) => format!("time({}ms)", t),
        Value::TimeMicros(t) => format!("time({}µs)", t),
        Value::TimestampMillis(t) => format!("ts({}ms)", t),
        Value::TimestampMicros(t) => format!("ts({}µs)", t),
        Value::TimestampNanos(t) => format!("ts({}ns)", t),
        Value::LocalTimestampMillis(t) => format!("local_ts({}ms)", t),
        Value::LocalTimestampMicros(t) => format!("local_ts({}µs)", t),
        Value::LocalTimestampNanos(t) => format!("local_ts({}ns)", t),
        Value::Duration(d) => format!("{:?}", d),
        Value::Uuid(u) => u.to_string(),
        Value::BigDecimal(d) => d.to_string(),
    }
}

impl DataSource for AvroDataSource {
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
        self.total_indexed_rows()
    }

    fn is_eof(&self) -> bool {
        self.eof_reached
    }

    fn ensure_rows_loaded(&mut self, from: usize, up_to: usize) -> bool {
        let cache_end = self.cache_start + self.rows.len();

        // Already cached
        if from >= self.cache_start && up_to <= cache_end {
            return false;
        }

        tracing::debug!(
            from,
            up_to,
            cache_start = self.cache_start,
            cache_end,
            reader_pos = self.reader_position,
            "ensure_rows_loaded: cache miss"
        );

        // Can extend forward from current cache
        if from >= self.cache_start && from <= cache_end && self.reader_position == cache_end {
            let read_count = (up_to.saturating_sub(cache_end)).max(READ_AHEAD_ROWS);
            tracing::debug!(read_count, "ensure_rows_loaded: extending forward");
            let result = self.read_forward(read_count);
            self.evict_if_needed(from);
            return result;
        }

        // Need to seek to a different position
        tracing::debug!("ensure_rows_loaded: seeking via load_window");
        let result = self.load_window(from, up_to);
        self.evict_if_needed(from);
        result
    }
}

impl DataView for AvroDataSource {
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
    use apache_avro::types::Record;
    use apache_avro::{Schema, Writer};
    use std::io::Write;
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
            Some(&vec![
                "Alice".to_string(),
                "30".to_string(),
                "NYC".to_string()
            ])
        );
        assert_eq!(
            source.get_row(1),
            Some(&vec![
                "Bob".to_string(),
                "25".to_string(),
                "LA".to_string()
            ])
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
        assert_eq!(row[0], "Name180");

        // Seek backward to the beginning
        source.ensure_rows_loaded(0, 50);
        let row = source.get_row(0).unwrap();
        assert_eq!(row[0], "Name0");
        let row = source.get_row(10).unwrap();
        assert_eq!(row[0], "Name10");

        // Seek to a middle block
        source.ensure_rows_loaded(75, 125);
        let row = source.get_row(75).unwrap();
        assert_eq!(row[0], "Name75");
        let row = source.get_row(99).unwrap();
        assert_eq!(row[0], "Name99");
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
    fn test_column_widths_minimum() {
        let file = create_test_avro(
            SIMPLE_SCHEMA,
            vec![vec![
                ("name", Value::String("A".to_string())),
                ("age", Value::Int(1)),
                ("city", Value::String("B".to_string())),
            ]],
        );
        let source = AvroDataSource::new(file.path()).unwrap();

        for width in source.columns().widths() {
            assert!(*width >= MIN_COLUMN_WIDTH);
        }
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
            Some(&vec!["1".to_string(), "Alice".to_string()])
        );
        assert_eq!(
            source.get_row(1),
            Some(&vec!["2".to_string(), "".to_string()])
        );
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
                ("double_field", Value::Double(3.14159)),
                ("bytes_field", Value::Bytes(vec![1, 2, 3, 4])),
            ]],
        );

        let source = AvroDataSource::new(file.path()).unwrap();
        let row = source.get_row(0).unwrap();

        assert_eq!(row[0], "true");
        assert_eq!(row[1], "9999999999");
        assert!(row[2].starts_with("3.14"));
        assert_eq!(row[3], "<4 bytes>");
    }
}

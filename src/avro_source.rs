use crate::columns::Columns;
use crate::data_source::DataSource;
use crate::data_view::DataView;
use apache_avro::types::Value;
use apache_avro::Reader;
use std::fs::File;
use std::io::{BufReader, Seek, SeekFrom};
use std::path::Path;

const SAMPLE_ROWS: usize = 100;
const MIN_COLUMN_WIDTH: f32 = 80.0;
const MAX_COLUMN_WIDTH: f32 = 500.0;
const CHAR_WIDTH: f32 = 8.0;
const LOAD_BATCH_SIZE: usize = 1000;

/// ~1GB memory limit for cached rows
const MAX_MEMORY_BYTES: usize = 1024 * 1024 * 1024;

pub struct AvroDataSource {
    /// File handle kept open to avoid repeated open/close overhead
    file: File,
    headers: Vec<String>,
    columns: Columns,
    /// Cached rows - kept in memory for fast backward scrolling.
    /// Limited to approximately MAX_MEMORY_BYTES.
    rows: Vec<Vec<String>>,
    /// Rough estimate of memory used by cached rows
    estimated_memory: usize,
    eof_reached: bool,
}

impl AvroDataSource {
    pub fn new(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let file = File::open(path)?;
        let reader = Reader::new(BufReader::new(file))?;

        let headers = extract_headers_from_schema(reader.writer_schema());

        let num_columns = headers.len();
        let mut max_widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();

        let mut rows = Vec::new();
        let mut eof_reached = false;
        let mut count = 0;
        let mut estimated_memory = 0usize;

        for result in reader {
            match result {
                Ok(value) => {
                    let row = avro_value_to_row(&value, &headers);
                    for (i, field) in row.iter().enumerate() {
                        if i < max_widths.len() {
                            max_widths[i] = max_widths[i].max(field.len());
                        }
                        estimated_memory += field.len() + std::mem::size_of::<String>();
                    }
                    rows.push(row);
                    count += 1;
                    if count >= SAMPLE_ROWS {
                        break;
                    }
                }
                Err(e) => return Err(Box::new(e)),
            }
        }

        if count < SAMPLE_ROWS {
            eof_reached = true;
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

        // Reopen file to keep handle for future reads
        let file = File::open(path)?;

        Ok(Self {
            file,
            headers,
            columns: Columns::new(column_widths),
            rows,
            estimated_memory,
            eof_reached,
        })
    }

    /// Load more rows by seeking to the beginning and skipping already-loaded rows.
    ///
    /// NOTE: The apache-avro Reader API doesn't support seeking to arbitrary positions
    /// within the file because:
    /// 1. Avro files are block-based with variable-length compressed blocks
    /// 2. The Reader always needs to parse the file header to get the schema
    /// 3. Block boundaries are not exposed by the high-level Reader API
    ///
    /// For extremely large remote files, a more sophisticated approach would involve:
    /// - Parsing block sync markers to track block positions
    /// - Using the lower-level avro APIs to read individual blocks
    /// - Implementing a block-level cache
    ///
    /// The current approach is acceptable because:
    /// - Rows are cached in memory (up to ~1GB), so backward scrolling is instant
    /// - Forward scrolling only triggers re-reading when we need rows beyond the cache
    /// - The skip operation is fast for local files (just iteration without allocation)
    fn load_more_rows(&mut self, count: usize) -> bool {
        // Check memory limit - stop loading if we've cached enough
        if self.estimated_memory >= MAX_MEMORY_BYTES {
            return false;
        }

        // Seek to beginning and create a new reader
        if self.file.seek(SeekFrom::Start(0)).is_err() {
            return false;
        }

        // Clone the file handle for the reader (try_clone keeps both handles valid)
        let file_clone = match self.file.try_clone() {
            Ok(f) => f,
            Err(_) => return false,
        };

        let reader = match Reader::new(BufReader::new(file_clone)) {
            Ok(r) => r,
            Err(_) => return false,
        };

        let skip_count = self.rows.len();
        let mut loaded = false;
        let mut current = 0;

        for result in reader {
            // Skip already-loaded rows (fast: no string allocation, just decode and discard)
            if current < skip_count {
                current += 1;
                continue;
            }

            // Stop if we've hit the memory limit
            if self.estimated_memory >= MAX_MEMORY_BYTES {
                return loaded;
            }

            match result {
                Ok(value) => {
                    let row = avro_value_to_row(&value, &self.headers);
                    for field in &row {
                        self.estimated_memory += field.len() + std::mem::size_of::<String>();
                    }
                    self.rows.push(row);
                    loaded = true;

                    if self.rows.len() >= skip_count + count {
                        return loaded;
                    }
                }
                Err(_) => continue,
            }
        }

        self.eof_reached = true;
        loaded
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
        self.rows.get(index)
    }

    fn known_row_count(&self) -> usize {
        self.rows.len()
    }

    fn is_eof(&self) -> bool {
        self.eof_reached
    }

    fn ensure_rows_loaded(&mut self, up_to: usize) -> bool {
        if self.eof_reached || up_to <= self.rows.len() {
            return false;
        }

        let rows_to_load = (up_to - self.rows.len()).max(LOAD_BATCH_SIZE);
        self.load_more_rows(rows_to_load)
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
        let schema = Schema::parse_str(schema_json).unwrap();
        let mut file = NamedTempFile::new().unwrap();

        {
            let mut writer = Writer::new(&schema, &mut file);
            for fields in records {
                let mut record = Record::new(&schema).unwrap();
                for (name, value) in fields {
                    record.put(name, value);
                }
                writer.append(record).unwrap();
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

        let file = create_test_avro(SIMPLE_SCHEMA, records);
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

        let file = create_test_avro(SIMPLE_SCHEMA, records);
        let mut source = AvroDataSource::new(file.path()).unwrap();

        assert_eq!(source.known_row_count(), SAMPLE_ROWS);
        assert!(!source.is_eof());

        let loaded = source.ensure_rows_loaded(150);
        assert!(loaded);
        assert!(source.known_row_count() >= 150);

        source.ensure_rows_loaded(1000);
        assert_eq!(source.known_row_count(), 200);
        assert!(source.is_eof());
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

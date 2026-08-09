//! Writing one cell's value to a file the user picks.
//!
//! Separate from the detail window that offers it: choosing a destination and
//! putting a gigabyte in it has nothing to do with drawing the window, and
//! unlike everything the window shows, a save is not capped — a file standing
//! in for a cell has to be the cell, not a prefix of it.
//!
//! The value still passes through memory whole, because every format's reader
//! decodes a value in one piece. Nothing here shortens it; a value larger than
//! memory is a limit of the readers, to be lifted there.

use crate::cell::CellRef;
use crate::data_source::{read_cell, CellExtent, SharedSource};
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where a save takes the bytes from.
pub enum SaveSource {
    /// The value as the table already holds it — text, a number, a short
    /// blob. Nothing was dropped on the way in, so this is all of it.
    Value(Vec<u8>),
    /// A binary value the row cache kept only the size of. Read back from
    /// the file whole, which is more than any view of it holds.
    Cell {
        data: SharedSource,
        row: usize,
        column: usize,
    },
}

/// How a save ended, as reported back to the window that started it.
#[derive(Debug, Clone)]
pub enum SaveOutcome {
    /// The dialog closed without a destination.
    Cancelled,
    Written(PathBuf),
    Failed(SaveError),
}

/// Why a save did not happen.
#[derive(Debug, Clone)]
pub enum SaveError {
    /// The source could not produce the value — the same reason the hex
    /// pane can come up empty.
    Unavailable,
    /// The destination could not be written. Held behind an [`Arc`] because
    /// it travels in a message, and messages clone while [`io::Error`] does
    /// not.
    Write(Arc<io::Error>),
}

/// Ask for a destination and write the value there.
///
/// The dialog is native and modal to the desktop, not to the app: the window
/// underneath keeps rendering, and a save of any size runs to its end without
/// the UI waiting on it.
pub async fn save(source: SaveSource, suggested_name: String) -> SaveOutcome {
    let Some(handle) = rfd::AsyncFileDialog::new()
        .set_title("Save cell value")
        .set_file_name(suggested_name)
        .save_file()
        .await
    else {
        return SaveOutcome::Cancelled;
    };

    let path = handle.path().to_path_buf();
    // Reading a blob and writing it out both take as long as the value is
    // large, and neither may happen on the UI thread
    tokio::task::spawn_blocking(move || match source.write_to(&path) {
        Ok(()) => SaveOutcome::Written(path),
        Err(e) => {
            tracing::warn!(%e, ?path, "failed to save cell value");
            SaveOutcome::Failed(e)
        }
    })
    .await
    .expect("cell save worker panicked")
}

impl SaveSource {
    /// Blocks on both the read and the write: worker threads only.
    fn write_to(self, path: &Path) -> Result<(), SaveError> {
        let bytes = self.bytes().ok_or(SaveError::Unavailable)?;
        tracing::info!(bytes = bytes.len(), ?path, "saving cell value");
        Ok(fs::write(path, bytes)?)
    }

    fn bytes(self) -> Option<Vec<u8>> {
        match self {
            Self::Value(bytes) => Some(bytes),
            Self::Cell { data, row, column } => read_cell(&data, row, column, CellExtent::Whole)
                .map(|content| content.bytes),
        }
    }
}

/// The name the dialog opens with.
///
/// Names the cell by the file it came from and its place in that file, at the
/// row and column numbers the table itself shows, so saving several cells of
/// one table does not have the user overwrite their own work.
pub fn suggested_name(file_name: &str, cell: &CellRef) -> String {
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or("cell");
    // The same rule [`CellValue::file_bytes`] saves by, so the extension
    // always describes what actually lands in the file
    let extension = if cell.value.as_text().is_some() {
        "txt"
    } else {
        "bin"
    };
    format!("{stem}-r{}c{}.{extension}", cell.row + 1, cell.column + 1)
}

impl From<io::Error> for SaveError {
    fn from(error: io::Error) -> Self {
        Self::Write(Arc::new(error))
    }
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("this value could not be read"),
            Self::Write(error) => error.fmt(f),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell::{CellBytes, CellValue};
    use crate::data_source::{DataSource, TableData};
    use crate::parquet_source::ParquetDataSource;
    use arrow::array::{ArrayRef, BinaryArray, RecordBatch};
    use parquet::arrow::ArrowWriter;
    use std::sync::Mutex;
    use tempfile::{NamedTempFile, TempDir};

    fn cell(row: usize, column: usize, value: CellValue) -> CellRef {
        CellRef { row, column, value }
    }

    #[test]
    fn test_a_value_is_written_byte_for_byte() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("value.bin");

        SaveSource::Value(vec![0xde, 0xad, 0xbe, 0xef])
            .write_to(&path)
            .unwrap();

        assert_eq!(fs::read(&path).unwrap(), vec![0xde, 0xad, 0xbe, 0xef]);
    }

    #[test]
    fn test_an_unwritable_destination_reports_why() {
        let dir = TempDir::new().unwrap();
        // A directory that is not there, so the write fails without needing
        // permissions the test suite cannot rely on
        let path = dir.path().join("missing").join("value.bin");

        let error = SaveSource::Value(Vec::new()).write_to(&path).unwrap_err();

        assert!(matches!(error, SaveError::Write(_)));
        assert!(!error.to_string().is_empty());
    }

    /// A one-row, one-column parquet file holding `blob`, and the source
    /// over it. The file has to outlive the source, so both come back.
    fn blob_source(blob: &[u8]) -> (NamedTempFile, SharedSource) {
        let batch = RecordBatch::try_from_iter(vec![(
            "payload",
            Arc::new(BinaryArray::from_vec(vec![blob])) as ArrayRef,
        )])
        .unwrap();

        let file = NamedTempFile::new().unwrap();
        let mut writer = ArrowWriter::try_new(file.reopen().unwrap(), batch.schema(), None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let source = ParquetDataSource::new(file.path()).unwrap();
        // The premise of the tests below: the row itself has no content to
        // save, only a size
        assert!(source.get_row(0).unwrap()[0].needs_full_read());

        (file, Arc::new(Mutex::new(Box::new(source) as Box<dyn TableData>)))
    }

    /// A blob the row cache keeps only the size of: the case a save cannot
    /// serve out of the window, and the reason [`SaveSource::Cell`] exists.
    #[test]
    fn test_a_blob_the_cache_dropped_is_saved_whole() {
        let blob: Vec<u8> = (0..=255u8).cycle().take(10_000).collect();
        let (_file, data) = blob_source(&blob);

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("payload.bin");
        SaveSource::Cell {
            data,
            row: 0,
            column: 0,
        }
        .write_to(&path)
        .unwrap();

        assert_eq!(fs::read(&path).unwrap(), blob);
    }

    #[test]
    fn test_a_cell_that_cannot_be_read_leaves_no_file_behind() {
        let (_file, data) = blob_source(&[0u8; 64]);
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nothing.bin");

        let error = SaveSource::Cell {
            data,
            // Past the last row, so the source has no reader to offer
            row: 99,
            column: 0,
        }
        .write_to(&path)
        .unwrap_err();

        assert!(matches!(error, SaveError::Unavailable));
        assert!(!path.exists(), "a failed save must not create the file");
    }

    /// The extension and the content are decided by the same rule; a number
    /// named `.txt` that holds machine bytes is the failure this guards.
    #[test]
    fn test_a_number_saves_as_the_text_its_name_promises() {
        let number = cell(0, 0, CellValue::from(9999999999i64));
        assert!(suggested_name("orders.parquet", &number).ends_with(".txt"));

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("number.txt");
        SaveSource::Value(number.value.file_bytes().into_owned())
            .write_to(&path)
            .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "9999999999");
    }

    #[test]
    fn test_the_suggested_name_places_the_cell_in_its_file() {
        // Row and column as the table numbers them, counting from one
        let name = suggested_name("orders.parquet", &cell(11, 2, CellValue::from("text")));
        assert_eq!(name, "orders-r12c3.txt");
    }

    #[test]
    fn test_a_blob_is_suggested_as_binary() {
        let blob = cell(0, 0, CellValue::Bytes(CellBytes::Size(4096)));
        assert_eq!(suggested_name("data.avro", &blob), "data-r1c1.bin");
    }

    #[test]
    fn test_a_nameless_file_still_suggests_a_name() {
        assert_eq!(
            suggested_name("", &cell(0, 0, CellValue::from(42i64))),
            "cell-r1c1.txt"
        );
    }
}

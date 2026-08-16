use crate::cell::{CellRef, CellValue};
use crate::cell_save::{SaveError, SaveOutcome};
use crate::data_source::{CellContent, CellExtent};
use crate::hex_dump::LineLayout;
use crate::virtual_scroll::VirtualScroll;
use crate::{gzip, hex_dump, json_format, xml_format, Message};
use iced::alignment::{Horizontal, Vertical};
use iced::widget::operation::{self, AbsoluteOffset};
use iced::widget::scrollable::{Direction, Scrollbar};
use iced::widget::text::{LineHeight, Wrapping};
use iced::widget::{button, column, container, scrollable, text, Id, Row};
use iced::{window, Background, Border, Color, Element, Fill, Font, Length, Size, Task, Theme};
use std::path::PathBuf;
use std::str;
use std::sync::Arc;

/// Height one dump line is laid out at. Set on the text itself as well, so
/// the scroll strip and the lines it scrolls always agree.
const LINE_HEIGHT: f32 = 17.0;

/// Pane height assumed until the scrollable reports its own. Generous on
/// purpose: rendering lines nobody looks at costs a string, while rendering
/// too few leaves a gap under the dump.
const ASSUMED_PANE_HEIGHT: f32 = 1200.0;

/// Lines rendered past the viewport, so a scroll step never shows a gap
/// before the next frame arrives.
const LINE_BUFFER: usize = 4;

/// Size the dump is set at.
const DUMP_TEXT_SIZE: f32 = 13.0;

/// Width of one dump character. Monospace faces sit near 0.6 em; this errs
/// wide on purpose, so a window on the boundary between two line widths
/// picks the narrower one instead of one that scrolls sideways.
const CHAR_WIDTH: f32 = DUMP_TEXT_SIZE * 0.62;

/// Width the dump loses to its padding and the scrollbar beside it.
const PANE_CHROME: f32 = 40.0;

/// Cap on what the Copy button puts on the clipboard. The pane itself shows
/// everything it holds — but a clipboard is no place for a gigabyte.
const MAX_CLIPBOARD_BYTES: usize = 64 * 1024;

/// Most text the window will lay out.
///
/// The text pane hands the whole value to one widget, so its cost is the
/// value's size — and every window belongs to the same process, so a pause
/// spent shaping glyphs is the whole app's. Past this the window opens on the
/// byte view, which renders a screenful whatever the value's size. Save is
/// unaffected: it writes the value, not what the window shows.
const MAX_TEXT_BYTES: usize = 1024 * 1024;

/// Most text the window will try to lay out.
///
/// Laying a value out costs more than showing it and is paid for twice over:
/// parsing and writing happen on the thread every window shares, and the
/// result can be many times the size of what went in — a megabyte of deeply
/// nested JSON takes about a quarter of a second and passes through twenty
/// megabytes on the way. Half of what the pane will hold is the compromise:
/// documents this size are ordinary in a blob column, and the window still
/// shows the ones past it, unformatted.
const MAX_FORMAT_BYTES: usize = MAX_TEXT_BYTES / 2;

/// Most a compressed value will be allowed to become.
///
/// A ratio is not a size: a few kilobytes of gzip can name a gigabyte, and it
/// is the thread every window shares that would be inflating it. Far past what
/// the text view holds, because the byte view can show a value this big, and a
/// document worth reading is often larger than the pane's own cap.
const MAX_INFLATED_BYTES: usize = 64 * 1024 * 1024;

/// The mark a value may open with to say that it is UTF-8.
///
/// Encoding, not content: it is what a writer put in front of the value, not
/// something the value says. The text view starts after it, while the byte
/// view and a save still have it — those are about the bytes.
const BYTE_ORDER_MARK: char = '\u{FEFF}';

/// A projection of the cell value; one tab each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailTab {
    /// The value as the table renders it, over as many lines as it takes.
    Text,
    /// Offset / hex / ASCII dump of the value's bytes.
    Hex,
}

/// How the text tab lays the value out.
///
/// More renderings are expected here as formats a column carries as text get
/// recognised — CSV within a cell, or a decoded protobuf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextFormat {
    /// What the file holds, less the mark that says how it is encoded.
    Raw,
    /// The same value re-indented as JSON.
    Json,
    /// The same value re-indented as XML.
    Xml,
}

impl TextFormat {
    fn label(self) -> &'static str {
        match self {
            Self::Raw => "Unformatted",
            Self::Json => "JSON",
            Self::Xml => "XML",
        }
    }
}

/// Which bytes the byte view is dumping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DumpSource {
    /// The bytes the file holds.
    Original,
    /// The same value uncompressed.
    Ungzipped,
}

impl DumpSource {
    fn label(self) -> &'static str {
        match self {
            Self::Original => "Original",
            Self::Ungzipped => "Ungzipped",
        }
    }
}

/// Something that happened in a detail window.
///
/// One message type for the whole window, so the app routes by window id in
/// a single place however many tabs and controls land here later.
#[derive(Debug, Clone)]
pub enum DetailMessage {
    SelectTab(DetailTab),
    SelectFormat(TextFormat),
    SelectDump(DumpSource),
    /// Content read from the file arrived; None when it could not be read.
    Loaded(Option<Arc<CellContent>>),
    /// The dump scrolled. `pane_height` comes from the scrollable itself,
    /// which is the only thing that knows how tall the dump area really is.
    Scrolled { offset: f32, pane_height: f32 },
    Copy,
    /// A save the app ran on this window's behalf finished.
    Saved(SaveOutcome),
}

/// What the Save button has been up to, as the window reports it.
enum SaveState {
    /// Nothing saved yet, or the last attempt was called off.
    Idle,
    /// A destination is being chosen, or the bytes are on their way to it.
    Busy,
    Written(PathBuf),
    Failed(SaveError),
}

/// The value's text form, or why the window will not show one.
enum TextView {
    /// Bytes that read as nothing but bytes, so the window shows the byte
    /// view alone: hex digits are not a text rendering of a blob.
    Binary,
    Shown {
        text: String,
        /// The same value laid out, and which format that turned out to be —
        /// one at most, since a value opening with `<?xml` is not also JSON.
        /// Built once with the view rather than per frame, and kept beside the
        /// original because the selector switches between them at no notice.
        formatted: Option<(TextFormat, String)>,
    },
    /// Text past [`MAX_TEXT_BYTES`], kept as its length alone — holding the
    /// string would cost the memory without a pane to put it in.
    TooLong(usize),
}

impl TextView {
    fn of(value: &CellValue) -> Self {
        match value.as_text() {
            None => Self::Binary,
            Some(text) if text.len() > MAX_TEXT_BYTES => Self::TooLong(text.len()),
            Some(text) => Self::shown(text),
        }
    }

    fn shown(mut text: String) -> Self {
        // In front of the value, the mark hides the `<?xml` or the `{` that
        // says which format this is — and shows up in the pane as a character
        // nobody can see
        if text.starts_with(BYTE_ORDER_MARK) {
            text.drain(..BYTE_ORDER_MARK.len_utf8());
        }
        // Checked going in and coming out: what a value costs to lay out is
        // its own size, and what the pane then has to shape is the size of the
        // result, which is the larger of the two
        let formatted = (text.len() <= MAX_FORMAT_BYTES)
            .then(|| laid_out(&text))
            .flatten()
            .filter(|(_, out)| out.len() <= MAX_TEXT_BYTES);
        Self::Shown { text, formatted }
    }

    /// The text a binary value turns out to hold, if it holds any.
    ///
    /// A byte column is where a format without a string type keeps its
    /// strings: Avro and Parquet both carry JSON that way, and a window that
    /// offered nothing but hex digits for it would be hiding the value from
    /// the one person who asked to see it.
    fn of_bytes(bytes: &[u8]) -> Self {
        // A value with nothing in it is no evidence that the column is text,
        // and a tab claiming it reads as text would be saying more than the
        // bytes do. The byte view shows an empty value as plainly
        if bytes.is_empty() {
            return Self::Binary;
        }
        // Past the cap only the head is decoded. The rest could not be laid
        // out either way, and every window in the app shares the thread that
        // would be walking a gigabyte to find that out
        if bytes.len() > MAX_TEXT_BYTES {
            let head = &bytes[..MAX_TEXT_BYTES];
            let reads_as_text = match decode_head(head) {
                Some(text) => is_readable(text),
                None => decode_utf16(head).is_some_and(|text| is_readable(&text)),
            };
            return match reads_as_text {
                true => Self::TooLong(bytes.len()),
                false => Self::Binary,
            };
        }
        match str::from_utf8(bytes) {
            Ok(text) if is_readable(text) => Self::shown(text.to_string()),
            // Not UTF-8, which is most of what a byte column holds — but a
            // value that says it is UTF-16 gets read on its own terms
            _ => match decode_utf16(bytes) {
                Some(text) if is_readable(&text) => Self::shown(text),
                _ => Self::Binary,
            },
        }
    }

    /// The value as it came, if the window shows it at all.
    fn raw(&self) -> Option<&str> {
        match self {
            Self::Shown { text, .. } => Some(text),
            _ => None,
        }
    }

    /// The value laid out, and the format that turned out to be.
    fn formatted(&self) -> Option<(TextFormat, &str)> {
        match self {
            Self::Shown { formatted, .. } => {
                formatted.as_ref().map(|(format, out)| (*format, out.as_str()))
            }
            _ => None,
        }
    }

    /// The text in the rendering the selector is set to. Falls back to the
    /// value itself, so a format the view cannot produce leaves the pane
    /// showing the value rather than nothing.
    fn in_format(&self, format: TextFormat) -> Option<&str> {
        match self.formatted() {
            Some((laid_out, out)) if laid_out == format => Some(out),
            _ => self.raw(),
        }
    }

    /// The rendering a value opens on: the laid-out one where there is one,
    /// since a minified value on one line is what the window was opened to
    /// get away from.
    fn opening_format(&self) -> TextFormat {
        match self.formatted() {
            Some((format, _)) => format,
            None => TextFormat::Raw,
        }
    }
}

/// The value laid out, in whichever format it turns out to be written in.
///
/// Each formatter decides for itself whether the value is its business, and
/// they cannot both say yes: what opens a JSON document does not open an XML
/// one.
fn laid_out(text: &str) -> Option<(TextFormat, String)> {
    json_format::pretty(text)
        .map(|out| (TextFormat::Json, out))
        .or_else(|| xml_format::pretty(text).map(|out| (TextFormat::Xml, out)))
}

/// The head of a value as text, or None when it is not UTF-8 at all.
///
/// A character the caller's own cut split in half is not held against the
/// value — where a head ends says nothing about what it is — so what came
/// before the cut is what comes back.
fn decode_head(bytes: &[u8]) -> Option<&str> {
    match str::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(error) if error.error_len().is_none() => {
            str::from_utf8(&bytes[..error.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
}

/// The text a value holds when a byte-order mark says it is UTF-16, or None
/// for anything else.
///
/// The mark is the whole reason this is attempted. UTF-16 text and binary are
/// alike enough that guessing between them would turn blobs into mojibake,
/// and the mark settles the one thing about UTF-16 that the text itself
/// cannot say: which end of a pair comes first. Windows tooling writes XML
/// this way, which is how it reaches a blob column.
///
/// The mark is dropped with the encoding it describes, and a trailing odd
/// byte is ignored the same way [`decode_head`] ignores a split character:
/// where a truncated value ends says nothing about what it is.
fn decode_utf16(bytes: &[u8]) -> Option<String> {
    let (little_endian, body) = match bytes {
        [0xFF, 0xFE, body @ ..] => (true, body),
        [0xFE, 0xFF, body @ ..] => (false, body),
        _ => return None,
    };

    let units = body.chunks_exact(2).map(|pair| {
        let pair = [pair[0], pair[1]];
        match little_endian {
            true => u16::from_le_bytes(pair),
            false => u16::from_be_bytes(pair),
        }
    });
    char::decode_utf16(units).collect::<Result<String, _>>().ok()
}

/// Whether text is text to read, rather than bytes that happen to decode.
///
/// Control characters are what tells the two apart: a run of NUL bytes is
/// valid UTF-8, and a fixed-size binary column padded with them would open
/// on a text tab holding nothing anyone can see. Tabs and newlines are what
/// text is made of, so they do not count.
fn is_readable(text: &str) -> bool {
    !text
        .chars()
        .any(|char| char.is_control() && !matches!(char, '\t' | '\n' | '\r'))
}

/// What a value's bytes turn out to hold: the text to show, and — where they
/// had to be uncompressed to find it — the bytes that text was read from.
///
/// Compression is looked through rather than reported: a gzipped document is
/// the document, and a window that stopped at the gzip would be showing the
/// envelope instead of the letter.
fn read_content(bytes: &[u8]) -> (TextView, Option<Arc<Vec<u8>>>) {
    match gzip::inflate(bytes, MAX_INFLATED_BYTES) {
        Some(inflated) => (TextView::of_bytes(&inflated), Some(Arc::new(inflated))),
        None => (TextView::of_bytes(bytes), None),
    }
}

/// The value's bytes, or why they are not here.
enum Dump {
    /// Held as bytes, not as dump text: the text is four times the size, and
    /// only the handful of lines on screen are ever rendered.
    Ready(Arc<CellContent>),
    /// Content the row cache kept only the size of, being read from the file.
    Loading,
    /// The source could not produce the bytes.
    Unavailable,
}

/// Detail window for a single cell value.
///
/// More projections of the same value (parsed JSON, decoded timestamps, …)
/// are expected to land as sibling tabs.
pub struct CellDetail {
    /// The cell this window was opened on. Kept whole because a save goes
    /// back to the file for the value: what the window holds is capped, and
    /// a saved file must not be.
    cell: CellRef,
    text: TextView,
    dump: Dump,
    /// The value uncompressed, where it turned out to be a gzip stream. Kept
    /// beside the bytes the file holds rather than in place of them: the text
    /// is read from here, and the byte view offers both.
    inflated: Option<Arc<Vec<u8>>>,
    tab: DetailTab,
    /// Which rendering the text tab is showing.
    format: TextFormat,
    /// Which bytes the byte view is showing.
    dump_of: DumpSource,
    /// First dump line on screen. The pane renders from here, so a value of
    /// any size costs the same to show.
    first_line: usize,
    /// Height of the dump area, which is how many lines that is.
    pane_height: f32,
    /// How a dump line is laid out for the width the window has.
    layout: LineLayout,
    save: SaveState,
}

impl CellDetail {
    pub fn new(cell: CellRef) -> Self {
        let dump = if cell.value.needs_full_read() {
            Dump::Loading
        } else {
            Dump::Ready(Arc::new(CellContent::from_vec(
                cell.value.raw_bytes().into_owned(),
                CellExtent::Viewable,
            )))
        };
        // What a byte column holds is the only thing that says whether it is
        // text; bytes still on their way from the file get asked once they
        // arrive
        let (text, inflated) = match (&cell.value, &dump) {
            (CellValue::Bytes(_), Dump::Ready(content)) => read_content(&content.bytes),
            _ => (TextView::of(&cell.value), None),
        };

        Self {
            // A window without a text tab opens on the only one it has
            tab: if text.raw().is_some() {
                DetailTab::Text
            } else {
                DetailTab::Hex
            },
            format: text.opening_format(),
            // The byte view opens on the bytes the cell holds: that is what it
            // is for, and the uncompressed ones are a click away
            dump_of: DumpSource::Original,
            dump,
            inflated,
            text,
            cell,
            first_line: 0,
            pane_height: ASSUMED_PANE_HEIGHT,
            // What detail windows are opened at fits the classic line, and
            // the first resize brings whatever the window really got
            layout: LineLayout::CLASSIC,
            save: SaveState::Idle,
        }
    }

    /// The cell on show, which is what a save writes out.
    pub fn cell(&self) -> &CellRef {
        &self.cell
    }

    /// A save started elsewhere: the app owns the data source the value may
    /// have to be re-read from, so it runs the save and the window only
    /// reports on it.
    pub fn saving(&mut self) {
        self.save = SaveState::Busy;
    }

    /// Lay the dump out for a window this size.
    ///
    /// A wider window fits more groups on a line, which is most of the reason
    /// to widen one; in between it stretches the gaps, so the dump follows
    /// the window rather than waiting for a whole pair of groups to fit.
    ///
    /// Only a line that holds a different number of bytes moves the reader:
    /// the byte at the top of the pane is kept where it is, because that byte
    /// is what the user is reading and it now belongs to a different line at
    /// a different place on the strip — which is why the scrollbar has to be
    /// sent after it.
    pub fn resized(&mut self, window: window::Id, size: Size) -> Task<Message> {
        // The pane is never taller than the window it is in. The scrollable
        // reports its real height on the next scroll; until then, rendering
        // a few lines too many costs a string, while too few would leave a
        // gap under the dump for as long as nobody scrolls
        self.pane_height = size.height;

        let layout = LineLayout::fitting(dump_columns(size.width), self.len());
        let first_byte = self.first_line * self.layout.bytes();
        let rewrapped = layout.bytes() != self.layout.bytes();
        self.layout = layout;

        if !rewrapped {
            return Task::none();
        }
        self.first_line = first_byte / layout.bytes();

        operation::scroll_to(
            dump_id(window),
            AbsoluteOffset {
                x: None,
                y: Some(self.scroll(self.len()).offset_of(self.first_line)),
            },
        )
    }

    /// The bytes the byte view is showing: what the file holds, or what they
    /// uncompress to when the selector is set to that.
    fn dump_bytes(&self) -> Option<&[u8]> {
        let Dump::Ready(content) = &self.dump else {
            return None;
        };
        match (self.dump_of, &self.inflated) {
            (DumpSource::Ungzipped, Some(inflated)) => Some(inflated),
            _ => Some(&content.bytes),
        }
    }

    /// Bytes the dump has to show, zero until they arrive.
    fn len(&self) -> usize {
        self.dump_bytes().map_or(0, <[u8]>::len)
    }

    /// `window` is this window's own id, which a control that has to move the
    /// dump needs in order to name it.
    pub fn update(&mut self, window: window::Id, message: DetailMessage) -> Task<Message> {
        match message {
            DetailMessage::SelectTab(tab) => self.tab = tab,
            DetailMessage::SelectFormat(format) => self.format = format,
            DetailMessage::SelectDump(source) => {
                self.dump_of = source;
                // The two are different lengths, so every line is somewhere
                // else on the strip. Reading resumes from the top rather than
                // from wherever the old byte count put the viewport
                self.first_line = 0;
                return operation::scroll_to(
                    dump_id(window),
                    AbsoluteOffset {
                        x: Some(0.0),
                        y: Some(0.0),
                    },
                );
            }
            DetailMessage::Loaded(content) => {
                self.dump = match content {
                    Some(content) => {
                        let (text, inflated) = read_content(&content.bytes);
                        self.text = text;
                        self.inflated = inflated;
                        self.format = self.text.opening_format();
                        // Bytes that turn out to be text open on it, the same
                        // as a value that arrived as text would: the byte
                        // view was all this window had to offer while they
                        // were still coming
                        if self.text.raw().is_some() {
                            self.tab = DetailTab::Text;
                        }
                        Dump::Ready(content)
                    }
                    None => Dump::Unavailable,
                }
            }
            DetailMessage::Scrolled {
                offset,
                pane_height,
            } => {
                self.pane_height = pane_height;
                if self.dump_bytes().is_some() {
                    self.first_line = self.scroll(self.len()).row_at(offset.max(0.0) as f64);
                }
            }
            DetailMessage::Copy => {
                if let Some(text) = self.clipboard_text() {
                    return iced::clipboard::write(text);
                }
            }
            DetailMessage::Saved(outcome) => {
                self.save = match outcome {
                    SaveOutcome::Cancelled => SaveState::Idle,
                    SaveOutcome::Written(path) => SaveState::Written(path),
                    SaveOutcome::Failed(error) => SaveState::Failed(error),
                }
            }
        }
        Task::none()
    }

    /// What the visible tab puts on the clipboard, built only when asked:
    /// rendering a whole dump on every frame would undo the point of
    /// rendering the pane line by line.
    fn clipboard_text(&self) -> Option<String> {
        match (self.tab, &self.dump) {
            // The rendering on show, not the value behind it: what the Copy
            // button puts on the clipboard is what the window is showing
            (DetailTab::Text, _) => self.text.in_format(self.format).map(clipped),
            (DetailTab::Hex, Dump::Ready(_)) => {
                // The classic width, not the window's: a dump on the
                // clipboard is compared against hexdump and xxd output, and
                // one whose lines depend on how wide a window happened to be
                // lines up with neither
                self.dump_bytes().map(|bytes| {
                    hex_dump::dump(bytes, MAX_CLIPBOARD_BYTES, LineLayout::CLASSIC)
                })
            }
            (DetailTab::Hex, _) => None,
        }
    }

    /// `window` is the detail window's own id, which its controls send back
    /// so the app knows which of several open windows the event came from.
    pub fn view(&self, window: window::Id) -> Element<'_, Message> {
        let mut tabs = Row::new().spacing(2);
        if self.text.raw().is_some() {
            tabs = tabs.push(self.tab_button("Text", DetailTab::Text, window));
        }
        tabs = tabs.push(self.tab_button("Hex", DetailTab::Hex, window));

        let mut copy = button(text("Copy").size(13)).padding([6, 16]);
        // Copies the tab being looked at, so what lands on the clipboard is
        // what the window shows
        if self.can_copy() {
            copy = copy.on_press(Message::Detail(window, DetailMessage::Copy));
        }

        // Trailing dots, because the click opens a dialog rather than saving
        let mut save = button(text("Save…").size(13)).padding([6, 16]);
        if !matches!(self.save, SaveState::Busy) {
            save = save.on_press(Message::SaveCell(window));
        }

        // The selector sits under the pane it changes, on the left of the row
        // where the buttons that act on what it shows already are. One tab,
        // one selector: the text tab picks a rendering, the byte tab picks
        // which bytes
        let mut controls = Row::new().spacing(8).align_y(Vertical::Center);
        if let Some(selector) = self.pane_selector(window) {
            controls = controls.push(selector);
        }
        let actions = container(controls.push(self.save_status()).push(copy).push(save))
            .width(Fill)
            .align_x(Horizontal::Right)
            .padding(8);

        let pane = match self.tab {
            DetailTab::Text => self.text_pane(),
            DetailTab::Hex => self.hex_pane(window),
        };

        let mut content = column![container(tabs).padding([6, 8])];
        for notice in [self.long_text_notice(), self.truncation_notice()]
            .into_iter()
            .flatten()
        {
            content = content.push(notice);
        }

        content.push(pane).push(actions).into()
    }

    /// How the last save went, next to the button that started it.
    ///
    /// Takes the free width so the buttons stay put, and never wraps: a long
    /// destination path would otherwise grow the row it sits in.
    fn save_status(&self) -> Element<'_, Message> {
        let (message, color) = match &self.save {
            SaveState::Idle => (String::new(), Color::TRANSPARENT),
            SaveState::Busy => ("Saving…".to_string(), Color::from_rgb(0.65, 0.65, 0.70)),
            SaveState::Written(path) => (
                format!("Saved to {}", path.display()),
                Color::from_rgb(0.55, 0.80, 0.55),
            ),
            SaveState::Failed(error) => (
                format!("Could not save: {}", error),
                Color::from_rgb(0.95, 0.55, 0.55),
            ),
        };

        text(message)
            .size(12)
            .color(color)
            .wrapping(Wrapping::None)
            .width(Fill)
            .into()
    }

    /// Says so when the file holds more than the window does, rather than
    /// letting the dump end without explanation.
    fn truncation_notice(&self) -> Option<Element<'_, Message>> {
        let Dump::Ready(content) = &self.dump else {
            return None;
        };
        if !content.is_truncated() {
            return None;
        }

        // Says what Save does too: the cap is the window's, not the value's
        Some(notice(format!(
            "Showing the first {} of {} — this value is larger than the viewer will hold. Save writes all of it.",
            human_size(content.bytes.len()),
            human_size(content.total_len),
        )))
    }

    /// Says why a value that has a text form is showing its bytes instead,
    /// rather than leaving a window with one tab and no explanation.
    fn long_text_notice(&self) -> Option<Element<'_, Message>> {
        let TextView::TooLong(len) = &self.text else {
            return None;
        };
        Some(notice(format!(
            "{} of text — too much to lay out, so this window shows its bytes. Save writes the text.",
            human_size(*len),
        )))
    }

    /// The whole value as text — the reason the window exists for values far
    /// longer than a table cell.
    ///
    /// Scrolled both ways rather than wrapped. A value long enough to open a
    /// window for is taller than the pane, and a minified JSON or a log line
    /// is wider than it — and wrapping is not the answer to the second: a
    /// scrollable lays its content out at unbounded width, so the wrap would
    /// never happen anyway, and folding a value's own lines in half hides
    /// where they really end.
    fn text_pane(&self) -> Element<'_, Message> {
        scrollable(
            container(
                text(self.text.in_format(self.format).unwrap_or_default())
                    .size(14)
                    .wrapping(Wrapping::None),
            )
            .padding(10),
        )
        .direction(Direction::Both {
            vertical: Scrollbar::default(),
            horizontal: Scrollbar::default(),
        })
        .height(Fill)
        .into()
    }

    /// The dump, rendered a screenful at a time against a scroll strip sized
    /// for the whole value, so a gigabyte scrolls as cheaply as a kilobyte.
    fn hex_pane(&self, window: window::Id) -> Element<'_, Message> {
        let bytes = match (&self.dump, self.dump_bytes()) {
            (Dump::Ready(_), Some(bytes)) => bytes,
            (Dump::Loading, _) => return status("Reading the value from the file…"),
            _ => return status("This value could not be read."),
        };

        let scroll = self.scroll(bytes.len());
        let total_lines = hex_dump::line_count(bytes.len(), self.layout);
        let (first_line, rendered) = self.block(total_lines);

        let dump = container(
            text(hex_dump::lines(bytes, first_line, rendered, self.layout))
                .font(Font::MONOSPACE)
                .size(DUMP_TEXT_SIZE)
                // Wrapping would fold a dump line in half and destroy the
                // column alignment that makes it readable
                .wrapping(Wrapping::None)
                .line_height(LineHeight::Absolute(LINE_HEIGHT.into())),
        )
        .padding([0, 10]);

        let lines = column![
            spacer(scroll.offset_of(first_line)),
            dump,
            spacer(scroll.space_after(first_line, rendered)),
        ]
        .height(Length::Fixed(scroll.content_height(first_line, rendered)));

        scrollable(lines)
            .id(dump_id(window))
            // A line still overflows a window too narrow for even the
            // classic width, so it scrolls sideways rather than rewrapping
            .direction(Direction::Both {
                vertical: Scrollbar::default(),
                horizontal: Scrollbar::default(),
            })
            .on_scroll(move |viewport| {
                Message::Detail(
                    window,
                    DetailMessage::Scrolled {
                        offset: viewport.absolute_offset().y,
                        // The scrollable knows the height the layout gave it;
                        // deriving it from the window would mean guessing at
                        // the tab bar, the actions row and the padding
                        pane_height: viewport.bounds().height,
                    },
                )
            })
            .height(Fill)
            .into()
    }

    fn scroll(&self, len: usize) -> VirtualScroll {
        VirtualScroll::new(LINE_HEIGHT, hex_dump::line_count(len, self.layout))
    }

    fn visible_lines(&self) -> usize {
        ((self.pane_height / LINE_HEIGHT).ceil() as usize).max(1) + LINE_BUFFER
    }

    /// The run of lines the pane renders: where it starts, and how many.
    ///
    /// Aligned to half a screen rather than to the line at the very top, so
    /// scrolling within it leaves the pane's text byte for byte what it was.
    /// Text that has not changed is text the renderer does not shape again,
    /// and shaping a screenful of dump on every scroll event is what makes a
    /// wide window crawl. Crossing into the next half screen is the one
    /// frame that pays for it.
    fn block(&self, total_lines: usize) -> (usize, usize) {
        let visible = self.visible_lines();
        let step = (visible / 2).max(1);
        let start = (self.first_line / step * step).min(total_lines.saturating_sub(1));
        // Half a screen of slack past the viewport, wherever in the block
        // the viewport currently sits
        (start, (visible + step).min(total_lines - start))
    }

    fn can_copy(&self) -> bool {
        match (self.tab, &self.dump) {
            (DetailTab::Text, _) => self.text.raw().is_some(),
            (DetailTab::Hex, Dump::Ready(_)) => true,
            (DetailTab::Hex, _) => false,
        }
    }

    /// Whether the text tab has more than one way to show this value, which
    /// is the only case the selector has anything to offer.
    fn has_format_choice(&self) -> bool {
        self.tab == DetailTab::Text && self.text.formatted().is_some()
    }

    /// Whether the byte view has a second set of bytes to offer, which it
    /// does when the value turned out to be compressed.
    fn has_dump_choice(&self) -> bool {
        self.tab == DetailTab::Hex && self.inflated.is_some()
    }

    /// Picks what the tab on show is showing: which rendering of the text, or
    /// which bytes. Absent where the value can be shown one way only, rather
    /// than offering a choice between something and itself.
    fn pane_selector(&self, window: window::Id) -> Option<Element<'_, Message>> {
        match self.tab {
            DetailTab::Text => self.format_selector(window),
            DetailTab::Hex => self.dump_selector(window),
        }
    }

    fn format_selector(&self, window: window::Id) -> Option<Element<'_, Message>> {
        if !self.has_format_choice() {
            return None;
        }
        let (laid_out, _) = self.text.formatted()?;

        let buttons = [TextFormat::Raw, laid_out].map(|format| {
            choice_button(
                format.label(),
                self.format == format,
                Message::Detail(window, DetailMessage::SelectFormat(format)),
            )
        });
        Some(Row::with_children(buttons).spacing(2).into())
    }

    fn dump_selector(&self, window: window::Id) -> Option<Element<'_, Message>> {
        if !self.has_dump_choice() {
            return None;
        }

        let buttons = [DumpSource::Original, DumpSource::Ungzipped].map(|source| {
            choice_button(
                source.label(),
                self.dump_of == source,
                Message::Detail(window, DetailMessage::SelectDump(source)),
            )
        });
        Some(Row::with_children(buttons).spacing(2).into())
    }

    fn tab_button(
        &self,
        label: &'static str,
        tab: DetailTab,
        window: window::Id,
    ) -> Element<'_, Message> {
        choice_button(
            label,
            self.tab == tab,
            Message::Detail(window, DetailMessage::SelectTab(tab)),
        )
    }
}

/// One of a set of choices, the selected one lit. Tabs and formats are the
/// same gesture on the same window, so they read as the same control.
fn choice_button(
    label: &'static str,
    selected: bool,
    message: Message,
) -> Element<'static, Message> {
    button(text(label).size(13))
        .padding([4, 12])
        .on_press(message)
        .style(move |_theme: &Theme, status| tab_style(selected, status))
        .into()
}

/// The clipboard's share of a text value, with a line saying what was left
/// out — the same cap and the same note the dump gets, because a value long
/// enough to freeze the clipboard is just as long on either tab.
///
/// Cuts on a character boundary: the cap counts bytes, and a string cannot
/// be split in the middle of one.
fn clipped(text: &str) -> String {
    if text.len() <= MAX_CLIPBOARD_BYTES {
        return text.to_string();
    }
    let end = (0..=MAX_CLIPBOARD_BYTES)
        .rev()
        .find(|index| text.is_char_boundary(*index))
        .unwrap_or(0);
    format!(
        "{}\n… {} more bytes not shown",
        &text[..end],
        text.len() - end
    )
}

/// A byte count in the largest unit that keeps it short.
fn human_size(bytes: usize) -> String {
    const UNITS: [&str; 4] = ["bytes", "KiB", "MiB", "GiB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[0])
    } else {
        format!("{:.1} {}", size, UNITS[unit])
    }
}

/// Empty space standing in for the dump lines above and below the viewport.
fn spacer(height: f32) -> Element<'static, Message> {
    container(text("")).height(Length::Fixed(height)).into()
}

/// The dump pane of one window, named so a resize can move it. Detail
/// windows are all built from the same view, so the name has to carry the
/// window with it or a resize would scroll every open dump.
fn dump_id(window: window::Id) -> Id {
    Id::from(format!("cell-dump-{:?}", window))
}

/// Dump characters a window this wide has room for.
fn dump_columns(window_width: f32) -> usize {
    ((window_width - PANE_CHROME).max(0.0) / CHAR_WIDTH) as usize
}

/// A line about the value rather than the value itself, across the top of
/// the window where it cannot be missed.
fn notice(message: String) -> Element<'static, Message> {
    container(text(message).size(12).color(Color::from_rgb(0.98, 0.83, 0.45)))
        .width(Fill)
        .padding([6, 10])
        .style(|_theme: &Theme| container::Style {
            background: Some(Background::Color(Color::from_rgb(0.24, 0.20, 0.12))),
            ..Default::default()
        })
        .into()
}

/// A line about the dump rather than the dump itself.
fn status(message: &str) -> Element<'_, Message> {
    container(text(message).size(13).color(Color::from_rgb(0.65, 0.65, 0.70)))
        .padding(10)
        .into()
}

fn tab_style(selected: bool, status: button::Status) -> button::Style {
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);

    let background = if selected {
        Some(Color::from_rgb(0.25, 0.27, 0.33))
    } else if hovered {
        Some(Color::from_rgb(0.20, 0.21, 0.26))
    } else {
        None
    };

    button::Style {
        background: background.map(Background::Color),
        text_color: if selected {
            Color::from_rgb(0.95, 0.95, 0.97)
        } else {
            Color::from_rgb(0.70, 0.70, 0.75)
        },
        border: Border {
            radius: 4.0.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell::{CellBytes, CellValue};
    use crate::data_source::MAX_CELL_BYTES;

    fn detail(value: CellValue) -> CellDetail {
        CellDetail::new(CellRef {
            row: 0,
            column: 0,
            value,
        })
    }

    /// Scroll the dump so `line` is the first one on screen.
    fn scroll_to_line(detail: &mut CellDetail, line: usize) {
        let offset = detail.scroll(detail.len()).offset_of(line);
        let _ = detail.update(window::Id::unique(), DetailMessage::Scrolled {
            offset,
            pane_height: 400.0,
        });
    }

    fn loaded(bytes: Vec<u8>) -> DetailMessage {
        DetailMessage::Loaded(Some(Arc::new(CellContent::from_vec(
            bytes,
            CellExtent::Viewable,
        ))))
    }

    #[test]
    fn test_text_value_opens_on_the_text_tab() {
        let detail = detail(CellValue::from("value"));
        assert_eq!(detail.tab, DetailTab::Text);
        assert_eq!(detail.clipboard_text(), Some("value".to_string()));
    }

    #[test]
    fn test_binary_value_has_only_the_hex_tab() {
        let detail = detail(CellValue::from(&[0x01u8, 0xab][..]));
        assert_eq!(detail.tab, DetailTab::Hex);
        assert!(matches!(detail.text, TextView::Binary));
        assert!(detail.clipboard_text().unwrap().contains("01 ab "));
    }

    #[test]
    fn test_bytes_holding_text_get_a_text_tab() {
        // What Avro and Parquet columns without a string type are full of
        let detail = detail(CellValue::from(&br#"{"id":1}"#[..]));

        assert_eq!(detail.tab, DetailTab::Text);
        assert_eq!(detail.text.raw(), Some(r#"{"id":1}"#));
    }

    #[test]
    fn test_json_opens_laid_out_with_the_original_a_click_away() {
        // The minified line is what the column holds and what the window was
        // opened to get away from, so the laid-out form is what it shows
        let mut detail = detail(CellValue::from(r#"{"id":1,"tags":["a","b"]}"#));

        assert_eq!(detail.format, TextFormat::Json);
        assert!(detail.has_format_choice());
        let shown = detail.text.in_format(detail.format).unwrap();
        assert_eq!(shown, r#"{ "id": 1, "tags": [ "a", "b" ] }"#);

        let _ = detail.update(window::Id::unique(), DetailMessage::SelectFormat(TextFormat::Raw));
        assert_eq!(
            detail.text.in_format(detail.format),
            Some(r#"{"id":1,"tags":["a","b"]}"#)
        );
    }

    #[test]
    fn test_a_value_too_large_to_lay_out_is_shown_as_it_is() {
        // Small enough for the pane, too large to spend the shared thread
        // parsing and writing out again
        let mut minified = String::from("{\"end\":true");
        while minified.len() < MAX_FORMAT_BYTES {
            minified.push_str(&format!(",\"key_{}\":1", minified.len()));
        }
        minified.push('}');
        assert!(minified.len() < MAX_TEXT_BYTES);

        let detail = detail(CellValue::from(minified.clone()));

        assert_eq!(detail.text.raw(), Some(minified.as_str()));
        assert!(detail.text.formatted().is_none());
        assert_eq!(detail.format, TextFormat::Raw);
        assert!(!detail.has_format_choice());
    }

    #[test]
    fn test_a_laid_out_value_too_large_for_the_pane_is_dropped() {
        // Indentation is what grows: a hundred levels deep, every line of a
        // long array carries two hundred spaces in front of it, so a value
        // well inside both caps going in lands far outside one coming out
        let deep = format!(
            "{}{}{}",
            "[".repeat(100),
            (0..20_000).map(|i| i.to_string()).collect::<Vec<_>>().join(","),
            "]".repeat(100)
        );
        assert!(deep.len() < MAX_FORMAT_BYTES);
        assert!(json_format::pretty(&deep).unwrap().len() > MAX_TEXT_BYTES);

        let detail = detail(CellValue::from(deep));

        assert!(detail.text.formatted().is_none());
        assert_eq!(detail.format, TextFormat::Raw);
    }

    #[test]
    fn test_text_that_is_not_json_is_offered_no_choice() {
        // A selector between a value and itself would be a control that does
        // nothing
        let detail = detail(CellValue::from("just a value"));

        assert_eq!(detail.format, TextFormat::Raw);
        assert!(!detail.has_format_choice());
        assert!(detail.format_selector(window::Id::unique()).is_none());
    }

    #[test]
    fn test_xml_opens_laid_out_with_the_original_a_click_away() {
        let mut detail = detail(CellValue::from(
            r#"<?xml version="1.0"?><root><item id="1">first</item></root>"#,
        ));

        assert_eq!(detail.format, TextFormat::Xml);
        assert_eq!(detail.text.formatted().map(|(format, _)| format), Some(TextFormat::Xml));
        assert!(detail.text.in_format(TextFormat::Xml).unwrap().lines().count() > 1);

        let _ = detail.update(window::Id::unique(), DetailMessage::SelectFormat(TextFormat::Raw));
        assert_eq!(
            detail.text.in_format(detail.format),
            Some(r#"<?xml version="1.0"?><root><item id="1">first</item></root>"#)
        );
    }

    fn gzipped(bytes: &[u8]) -> Vec<u8> {
        use flate2::write::GzEncoder;
        use std::io::Write;

        let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn test_a_compressed_document_is_read_as_the_document() {
        // The gzip is the envelope; what the window was opened on is the
        // letter, laid out like any other
        let document = br#"<?xml version="1.0"?><a>text</a>"#;
        let stream = gzipped(document);
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(stream.len())));

        let _ = detail.update(window::Id::unique(), loaded(stream));

        assert_eq!(detail.tab, DetailTab::Text);
        assert_eq!(detail.format, TextFormat::Xml);
        assert_eq!(detail.text.raw(), Some(str::from_utf8(document).unwrap()));
    }

    #[test]
    fn test_a_compressed_value_carries_its_encoding_too() {
        // Gzip, then UTF-16, then a document: each layer is looked through in
        // turn, which only works if they compose
        let stream = gzipped(&utf16(r#"<?xml version="1.0"?><a>text</a>"#, true));
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(stream.len())));

        let _ = detail.update(window::Id::unique(), loaded(stream));

        assert_eq!(detail.format, TextFormat::Xml);
        assert!(detail.text.raw().unwrap().starts_with("<?xml"));
    }

    #[test]
    fn test_the_byte_view_offers_both_sets_of_bytes() {
        let document = b"hello, compressed world";
        let stream = gzipped(document);
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(stream.len())));
        let _ = detail.update(window::Id::unique(), loaded(stream.clone()));
        let _ = detail.update(window::Id::unique(), DetailMessage::SelectTab(DetailTab::Hex));

        // What the cell holds is what the byte view opens on
        assert!(detail.has_dump_choice());
        assert_eq!(detail.dump_bytes(), Some(stream.as_slice()));
        assert_eq!(detail.len(), stream.len());

        let _ = detail.update(
            window::Id::unique(),
            DetailMessage::SelectDump(DumpSource::Ungzipped),
        );

        assert_eq!(detail.dump_bytes(), Some(document.as_slice()));
        // And it is the uncompressed bytes that get dumped: `hello`
        assert!(detail.clipboard_text().unwrap().contains("68 65 6c 6c 6f"));
    }

    #[test]
    fn test_switching_bytes_starts_the_dump_again_from_the_top() {
        // The two are different lengths, so the line the viewport was showing
        // is somewhere else entirely on the new strip
        let stream = gzipped(&vec![b'x'; 100_000]);
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(stream.len())));
        let _ = detail.update(window::Id::unique(), loaded(stream));
        scroll_to_line(&mut detail, 20);
        assert_eq!(detail.first_line, 20);

        let _ = detail.update(
            window::Id::unique(),
            DetailMessage::SelectDump(DumpSource::Ungzipped),
        );

        assert_eq!(detail.first_line, 0);
    }

    #[test]
    fn test_a_value_that_is_not_compressed_is_offered_no_choice() {
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(8)));
        let _ = detail.update(window::Id::unique(), loaded(b"plain text".to_vec()));
        let _ = detail.update(window::Id::unique(), DetailMessage::SelectTab(DetailTab::Hex));

        assert!(detail.inflated.is_none());
        assert!(!detail.has_dump_choice());
        assert!(detail.dump_selector(window::Id::unique()).is_none());
    }

    #[test]
    fn test_a_compressed_value_that_would_not_fit_stays_compressed() {
        // A ratio is not a size, and the window will not inflate a value it
        // has nowhere to put
        let stream = gzipped(&vec![0u8; MAX_INFLATED_BYTES + 1]);
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(stream.len())));

        let _ = detail.update(window::Id::unique(), loaded(stream));

        assert!(detail.inflated.is_none());
        assert_eq!(detail.tab, DetailTab::Hex);
    }

    #[test]
    fn test_a_byte_order_mark_does_not_hide_the_document() {
        // How a writer that announces UTF-8 leaves a blob: three bytes in
        // front of the declaration, which is where the window looks
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(br#"<?xml version="1.0"?><a>text</a>"#);
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(bytes.len())));

        let _ = detail.update(window::Id::unique(), loaded(bytes));

        assert_eq!(detail.tab, DetailTab::Text);
        assert_eq!(detail.format, TextFormat::Xml);
        // The mark is not the value, so the text starts where the value does
        assert!(detail.text.raw().unwrap().starts_with("<?xml"), "{:?}", detail.text.raw());
    }

    /// `text` encoded the way Windows tooling writes a document: a mark, then
    /// two bytes per unit.
    fn utf16(text: &str, little_endian: bool) -> Vec<u8> {
        let mark: u16 = 0xFEFF;
        std::iter::once(mark)
            .chain(text.encode_utf16())
            .flat_map(|unit| {
                let bytes = match little_endian {
                    true => unit.to_le_bytes(),
                    false => unit.to_be_bytes(),
                };
                bytes.into_iter()
            })
            .collect()
    }

    #[test]
    fn test_utf16_xml_reads_as_the_document_it_is() {
        // Every second byte is a NUL, so the value looks like binary until
        // the mark in front of it is taken at its word
        for little_endian in [true, false] {
            let bytes = utf16(r#"<?xml version="1.0"?><a>text</a>"#, little_endian);
            let mut detail = detail(CellValue::Bytes(CellBytes::Size(bytes.len())));

            let _ = detail.update(window::Id::unique(), loaded(bytes));

            assert_eq!(detail.tab, DetailTab::Text, "little_endian={}", little_endian);
            assert_eq!(detail.format, TextFormat::Xml);
            assert!(detail.text.raw().unwrap().starts_with("<?xml"));
        }
    }

    #[test]
    fn test_utf16_text_keeps_the_characters_that_needed_it() {
        // The reason a writer reaches for UTF-16 in the first place
        let bytes = utf16("héllo → 世界", true);
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(bytes.len())));

        let _ = detail.update(window::Id::unique(), loaded(bytes));

        assert_eq!(detail.text.raw(), Some("héllo → 世界"));
    }

    #[test]
    fn test_bytes_without_a_mark_are_not_read_as_utf16() {
        // Half of every blob would decode into something, and a viewer that
        // showed it would be inventing text the value does not hold
        let detail = detail(CellValue::Bytes(CellBytes::Inline(vec![0x3C, 0x00, 0x3F, 0x00])));

        assert!(matches!(detail.text, TextView::Binary));
        assert_eq!(detail.tab, DetailTab::Hex);
    }

    #[test]
    fn test_utf32_does_not_pass_itself_off_as_utf16() {
        // It opens with the same two bytes; what follows reads as NULs, which
        // is what tells text from bytes that happen to decode
        let mut bytes = vec![0xFF, 0xFE, 0x00, 0x00];
        bytes.extend_from_slice(&[0x3C, 0x00, 0x00, 0x00]);
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(bytes.len())));

        let _ = detail.update(window::Id::unique(), loaded(bytes));

        assert!(matches!(detail.text, TextView::Binary));
    }

    #[test]
    fn test_a_byte_order_mark_leaves_the_bytes_alone() {
        // The byte view is about the bytes, and a save writes the file's own
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(br#"{"id":1}"#);
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(bytes.len())));
        let _ = detail.update(window::Id::unique(), loaded(bytes));

        let _ = detail.update(window::Id::unique(), DetailMessage::SelectTab(DetailTab::Hex));
        assert!(detail.clipboard_text().unwrap().contains("ef bb bf"));
    }

    #[test]
    fn test_a_mark_inside_the_value_is_left_where_it_is() {
        // Only the one in front is encoding; further in it is a character the
        // value contains
        let text = format!("head{}tail", BYTE_ORDER_MARK);
        let detail = detail(CellValue::from(text.clone()));

        assert_eq!(detail.text.raw(), Some(text.as_str()));
    }

    #[test]
    fn test_a_format_the_value_is_not_falls_back_to_the_value() {
        // Nothing sets the selector to a format the value does not have, but
        // an empty pane would be the worst way to find out if anything did
        let detail = detail(CellValue::from(r#"{"id":1}"#));

        assert_eq!(detail.text.in_format(TextFormat::Xml), Some(r#"{"id":1}"#));
    }

    #[test]
    fn test_the_byte_view_has_no_format_to_pick() {
        // The dump is the dump whatever the text tab is set to
        let mut detail = detail(CellValue::from(r#"{"id":1}"#));
        let _ = detail.update(window::Id::unique(), DetailMessage::SelectTab(DetailTab::Hex));

        assert!(!detail.has_format_choice());
    }

    #[test]
    fn test_json_in_a_byte_column_is_laid_out_when_it_arrives() {
        // The row cache kept only the size, so the window finds out what it
        // has after the read — and lands on the same view a text cell would
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(32)));
        let _ = detail.update(window::Id::unique(), loaded(br#"{"event":"click","at":[1,2]}"#.to_vec()));

        assert_eq!(detail.tab, DetailTab::Text);
        assert_eq!(detail.format, TextFormat::Json);
        assert_eq!(
            detail.text.in_format(TextFormat::Json),
            Some(r#"{ "event": "click", "at": [ 1, 2 ] }"#)
        );
    }

    #[test]
    fn test_copy_takes_the_rendering_on_show() {
        let mut detail = detail(CellValue::from(r#"{"id":1}"#));
        assert_eq!(detail.clipboard_text(), Some(r#"{ "id": 1 }"#.to_string()));

        let _ = detail.update(window::Id::unique(), DetailMessage::SelectFormat(TextFormat::Raw));
        assert_eq!(detail.clipboard_text(), Some(r#"{"id":1}"#.to_string()));
    }

    #[test]
    fn test_bytes_that_only_decode_stay_binary() {
        // Valid UTF-8, every one of them, and not a thing to read: a text
        // tab here would show an empty pane over a value that has content
        for bytes in [vec![0u8; 8], vec![0x1b, 0x5b, 0x00, 0x07]] {
            let detail = detail(CellValue::from(&bytes[..]));
            assert!(matches!(detail.text, TextView::Binary), "{:?}", bytes);
            assert_eq!(detail.tab, DetailTab::Hex);
        }
    }

    #[test]
    fn test_a_value_with_no_bytes_claims_nothing() {
        // A text tab would be asserting the column reads as text, which no
        // bytes at all are evidence of
        let detail = detail(CellValue::from(&[][..]));

        assert!(matches!(detail.text, TextView::Binary));
        assert_eq!(detail.tab, DetailTab::Hex);
    }

    #[test]
    fn test_bytes_read_from_the_file_gain_the_text_tab() {
        // The size is all the row cache kept, so the window opens on hex and
        // only finds out what it has once the read comes back
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(64)));
        assert_eq!(detail.tab, DetailTab::Hex);

        let json = br#"{"event":"click","x":10}"#.to_vec();
        let _ = detail.update(window::Id::unique(), loaded(json.clone()));

        assert_eq!(detail.tab, DetailTab::Text);
        assert_eq!(detail.text.raw(), Some(str::from_utf8(&json).unwrap()));
    }

    #[test]
    fn test_bytes_read_from_the_file_stay_binary_when_they_are() {
        // A PNG header: not UTF-8, and nothing in front of it claiming an
        // encoding it should be read in
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(4)));
        let _ = detail.update(window::Id::unique(), loaded(vec![0x89, 0x50, 0x4e, 0x47]));

        assert_eq!(detail.tab, DetailTab::Hex);
        assert!(matches!(detail.text, TextView::Binary));
    }

    #[test]
    fn test_text_in_bytes_past_the_cap_says_so() {
        // The odd byte in front puts the cut inside a character on purpose:
        // where the head ends says nothing about what the value is
        let mut bytes = b"x".to_vec();
        bytes.extend("é".repeat(MAX_TEXT_BYTES / 2).into_bytes());
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(0)));

        let _ = detail.update(window::Id::unique(), loaded(bytes));

        assert!(matches!(detail.text, TextView::TooLong(_)));
        assert!(detail.long_text_notice().is_some());
        // Too much to lay out is not too much to look at
        assert_eq!(detail.tab, DetailTab::Hex);
    }

    #[test]
    fn test_number_dumps_big_endian_at_its_own_width() {
        // A number opens on its text tab; the dump is the other one
        let mut detail = detail(CellValue::from(1i32));
        let _ = detail.update(window::Id::unique(), DetailMessage::SelectTab(DetailTab::Hex));

        let dump = detail.clipboard_text().unwrap();
        assert!(dump.starts_with("00000000  00 00 00 01 "), "{}", dump);
    }

    #[test]
    fn test_large_binary_waits_for_the_file() {
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(64)));
        assert!(matches!(detail.dump, Dump::Loading));
        // Nothing to copy until the bytes arrive
        assert!(!detail.can_copy());

        let _ = detail.update(window::Id::unique(), loaded(vec![0xff; 3]));
        assert!(detail.can_copy());
        assert!(detail.clipboard_text().unwrap().contains("ff ff ff "));
    }

    #[test]
    fn test_unreadable_value_says_so() {
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(64)));
        let _ = detail.update(window::Id::unique(), DetailMessage::Loaded(None));
        assert!(matches!(detail.dump, Dump::Unavailable));
        assert!(!detail.can_copy());
    }

    #[test]
    fn test_a_whole_value_gets_no_truncation_notice() {
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(3)));
        let _ = detail.update(window::Id::unique(), loaded(vec![0u8; 3]));
        assert!(detail.truncation_notice().is_none());
    }

    #[test]
    fn test_a_capped_value_says_what_was_left_out() {
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(0)));
        // Standing in for a value past the cap, which no test should allocate
        let _ = detail.update(window::Id::unique(), DetailMessage::Loaded(Some(Arc::new(CellContent {
            bytes: vec![0u8; MAX_CELL_BYTES / 1024],
            total_len: MAX_CELL_BYTES * 3,
        }))));

        assert!(detail.truncation_notice().is_some());
    }

    #[test]
    fn test_a_window_knows_which_cell_it_saves() {
        // The position is what a save goes back to the file with
        let detail = CellDetail::new(CellRef {
            row: 7,
            column: 2,
            value: CellValue::Bytes(CellBytes::Size(4096)),
        });
        assert_eq!((detail.cell().row, detail.cell().column), (7, 2));
    }

    #[test]
    fn test_a_finished_save_names_its_file() {
        let mut detail = detail(CellValue::from("value"));
        detail.saving();
        assert!(matches!(detail.save, SaveState::Busy));

        let path = PathBuf::from("/tmp/value.txt");
        let _ = detail.update(window::Id::unique(), DetailMessage::Saved(SaveOutcome::Written(path.clone())));

        assert!(matches!(&detail.save, SaveState::Written(saved) if saved == &path));
    }

    #[test]
    fn test_a_cancelled_save_leaves_no_trace() {
        let mut detail = detail(CellValue::from("value"));
        detail.saving();

        let _ = detail.update(window::Id::unique(), DetailMessage::Saved(SaveOutcome::Cancelled));

        assert!(matches!(detail.save, SaveState::Idle));
    }

    #[test]
    fn test_a_failed_save_says_so() {
        let mut detail = detail(CellValue::from("value"));
        let _ = detail.update(window::Id::unique(), DetailMessage::Saved(SaveOutcome::Failed(
            SaveError::Unavailable,
        )));

        assert!(matches!(detail.save, SaveState::Failed(_)));
    }

    #[test]
    fn test_clipboard_stops_at_the_cap() {
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(0)));
        let _ = detail.update(window::Id::unique(), loaded(vec![0u8; MAX_CLIPBOARD_BYTES + 1]));

        let copied = detail.clipboard_text().unwrap();
        assert_eq!(copied.lines().last(), Some("… 1 more bytes not shown"));
    }

    #[test]
    fn test_text_past_the_cap_has_no_text_tab() {
        // One widget lays the whole string out, so a value this size would
        // stall every window in the app while it was shaped
        let detail = detail(CellValue::from("x".repeat(MAX_TEXT_BYTES + 1)));

        assert!(matches!(detail.text, TextView::TooLong(_)));
        assert_eq!(detail.tab, DetailTab::Hex);
        assert!(detail.long_text_notice().is_some());
        // Its bytes are still there to look at, and to copy from
        assert!(detail.can_copy());
        assert!(detail.clipboard_text().unwrap().contains("78 78 78"));
    }

    #[test]
    fn test_text_within_the_cap_still_opens_as_text() {
        let detail = detail(CellValue::from("x".repeat(MAX_TEXT_BYTES)));

        assert_eq!(detail.tab, DetailTab::Text);
        assert!(detail.long_text_notice().is_none());
    }

    #[test]
    fn test_a_binary_value_gets_no_long_text_notice() {
        // It never had a text form to withhold
        let detail = detail(CellValue::Bytes(CellBytes::Size(4096)));
        assert!(detail.long_text_notice().is_none());
    }

    #[test]
    fn test_text_stops_at_the_clipboard_cap_too() {
        // The tab every non-binary value opens on, so the cap has to hold
        // here as much as it does on the dump
        let detail = detail(CellValue::from("x".repeat(MAX_CLIPBOARD_BYTES + 5)));

        let copied = detail.clipboard_text().unwrap();
        assert_eq!(copied.lines().last(), Some("… 5 more bytes not shown"));
        assert!(copied.len() < MAX_CLIPBOARD_BYTES + 100);
    }

    #[test]
    fn test_a_clipped_value_keeps_its_characters_whole() {
        // A cut mid-character would panic on the slice, so it lands on the
        // boundary below the cap
        let text = "é".repeat(MAX_CLIPBOARD_BYTES);
        let clipped = clipped(&text);

        assert!(clipped.starts_with("é"));
        assert!(clipped.contains("more bytes not shown"));
    }

    #[test]
    fn test_a_short_value_is_copied_as_it_is() {
        assert_eq!(clipped("value"), "value");
    }

    #[test]
    fn test_scrolling_moves_the_rendered_window() {
        // A blob far past what any screen could hold at once
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(0)));
        let _ = detail.update(window::Id::unique(), loaded(vec![0u8; 1_000_000]));

        let target = 30_000;
        let offset = detail.scroll(1_000_000).offset_of(target);
        let _ = detail.update(window::Id::unique(), DetailMessage::Scrolled {
            offset,
            pane_height: 400.0,
        });

        // Lands within the strip's own precision, which is exact here
        assert_eq!(detail.first_line, target);
    }

    #[test]
    fn test_a_window_opens_on_the_classic_line() {
        // The size detail windows open at is the one the dump was designed
        // around; anything wider is what earns extra groups
        assert_eq!(detail(CellValue::from("value")).layout, LineLayout::CLASSIC);
    }

    #[test]
    fn test_a_narrow_window_keeps_the_classic_line() {
        // Splitting the groups up would make the dump unrecognisable; it
        // scrolls sideways instead
        let mut detail = detail(CellValue::from("value"));
        let _ = detail.resized(window::Id::unique(), Size::new(300.0, 460.0));

        assert_eq!(detail.layout, LineLayout::CLASSIC);
    }

    #[test]
    fn test_a_wider_window_earns_more_groups() {
        let mut detail = detail(CellValue::from("value"));
        let _ = detail.resized(window::Id::unique(), Size::new(1400.0, 460.0));

        assert_eq!(detail.layout.bytes(), 32);
    }

    #[test]
    fn test_a_small_resize_stretches_the_line_instead_of_rewrapping() {
        // Not yet room for another pair of groups, and the dump should still
        // follow the edge being dragged rather than sit there until it is
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(0)));
        let _ = detail.update(window::Id::unique(), loaded(vec![0u8; 100_000]));
        let _ = detail.resized(window::Id::unique(), Size::new(700.0, 460.0));
        scroll_to_line(&mut detail, 1_000);

        let before = detail.layout;
        let _ = detail.resized(window::Id::unique(), Size::new(760.0, 460.0));

        assert_ne!(detail.layout, before);
        assert_eq!(detail.layout.bytes(), before.bytes());
        // Nothing rewrapped, so the reader is left on the line they were on
        assert_eq!(detail.first_line, 1_000);
    }

    #[test]
    fn test_the_copied_dump_keeps_the_classic_width() {
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(0)));
        let _ = detail.update(window::Id::unique(), loaded(vec![0u8; 64]));
        let _ = detail.resized(window::Id::unique(), Size::new(1400.0, 460.0));
        assert!(detail.layout.bytes() > LineLayout::CLASSIC.bytes());

        // What is pasted gets compared against hexdump and xxd output; how
        // wide the window happened to be is no part of that
        assert_eq!(detail.clipboard_text().unwrap().lines().count(), 4);
    }

    #[test]
    fn test_a_resize_keeps_the_byte_on_top_of_the_dump() {
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(0)));
        let _ = detail.update(window::Id::unique(), loaded(vec![0u8; 100_000]));

        // Somewhere down the dump, which is where a width change would
        // otherwise land the reader on a different byte entirely
        let offset = detail.scroll(100_000).offset_of(1_000);
        let _ = detail.update(window::Id::unique(), DetailMessage::Scrolled {
            offset,
            pane_height: 400.0,
        });
        let was_on_top = detail.first_line * detail.layout.bytes();

        let _ = detail.resized(window::Id::unique(), Size::new(1400.0, 460.0));

        assert!(detail.layout.bytes() > LineLayout::CLASSIC.bytes());
        let now_on_top = detail.first_line * detail.layout.bytes();
        assert!(
            (now_on_top..now_on_top + detail.layout.bytes()).contains(&was_on_top),
            "byte {} fell off the first line, which starts at {}",
            was_on_top,
            now_on_top
        );
    }

    #[test]
    fn test_the_rendered_block_holds_still_while_scrolling_within_it() {
        let mut detail = detail(CellValue::Bytes(CellBytes::Size(0)));
        let _ = detail.update(window::Id::unique(), loaded(vec![0u8; 100_000]));
        let total = hex_dump::line_count(100_000, detail.layout);

        scroll_to_line(&mut detail, 100);
        let block = detail.block(total);
        let visible = detail.visible_lines();

        // A step of one line renders the same text, which is what lets the
        // renderer skip shaping it again
        scroll_to_line(&mut detail, 101);
        assert_eq!(detail.block(total), block);

        // And wherever the view lands, the block still covers the screen
        for line in 100..200 {
            scroll_to_line(&mut detail, line);
            let (start, len) = detail.block(total);
            assert!(start <= line, "block starts below the view at line {}", line);
            assert!(
                line + visible <= start + len,
                "block ends above the view at line {}",
                line
            );
        }
    }

    #[test]
    fn test_a_resize_sizes_the_pane_before_the_next_scroll() {
        // Nothing else reports the height until the user scrolls, and a
        // pane assumed shorter than it is would render a gap
        let mut detail = detail(CellValue::from("value"));
        let _ = detail.resized(window::Id::unique(), Size::new(660.0, 900.0));

        assert!(detail.visible_lines() >= (900.0 / LINE_HEIGHT) as usize);
    }

    #[test]
    fn test_the_pane_reports_its_own_height() {
        let mut detail = detail(CellValue::from("value"));
        let _ = detail.update(window::Id::unique(), DetailMessage::Scrolled {
            offset: 0.0,
            pane_height: 1.5 * ASSUMED_PANE_HEIGHT,
        });
        // Taller than what was assumed at open, so more lines are rendered
        assert!(detail.visible_lines() > (ASSUMED_PANE_HEIGHT / LINE_HEIGHT) as usize);
    }

    #[test]
    fn test_human_size_reads_in_the_right_unit() {
        assert_eq!(human_size(512), "512 bytes");
        assert_eq!(human_size(2048), "2.0 KiB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(human_size(MAX_CELL_BYTES), "1.0 GiB");
    }
}

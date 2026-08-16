mod avro_source;
mod cell;
mod cell_detail;
mod cell_menu;
mod cell_save;
mod columns;
mod csv_source;
mod data_source;
mod gzip;
mod hex_dump;
mod json_format;
mod parquet_source;
mod row_cache;
mod virtual_scroll;
mod virtual_table;
mod xml_format;

use avro_source::AvroDataSource;
use cell::{CellRef, Row};
use cell_detail::{CellDetail, DetailMessage};
use cell_menu::CellMenu;
use cell_save::SaveSource;
use columns::{Columns, SAMPLE_ROWS};
use csv_source::CsvDataSource;
use data_source::{CellExtent, SharedSource, TableData};
use iced::event::{self, Event};
use iced::keyboard::{self, Key};
use iced::widget::scrollable::Viewport;
use iced::widget::{center, column, container, mouse_area, stack, text};
use iced::{window, Element, Fill, Point, Size, Subscription, Task, Theme};
use parquet_source::ParquetDataSource;
use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn main() -> iced::Result {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    // A daemon, not an application: cell detail views open as extra
    // windows, which the single-window application runtime cannot do
    iced::daemon(App::boot, App::update, App::view)
        .title(App::title)
        .theme(App::theme)
        .subscription(App::subscription)
        .run()
}

/// State for an active column resize operation
#[derive(Debug, Clone)]
pub struct ColumnResizeState {
    /// Index of the column being resized
    pub column: usize,
    /// X position where the drag started
    pub start_x: f32,
    /// Column width when drag started
    pub start_width: f32,
}

/// A row-loading job for the worker thread.
#[derive(Debug, Clone, Copy)]
pub enum LoadRequest {
    /// Make rows `[from..up_to)` available for rendering.
    Rows { from: usize, up_to: usize },
    /// Discover the total row count (sources like CSV and Avro only learn
    /// it by reading) and load the last screenful.
    ScanToEnd { visible_count: usize },
}

impl LoadRequest {
    /// Which of two queued requests to keep — only one waits at a time.
    ///
    /// A scan to the end subsumes any row window: it ends by loading the last
    /// screenful, which is where the view is headed anyway. The other way
    /// round, the End key would be dropped by whatever scroll event landed
    /// next, and the user would see nothing happen at all.
    fn or_pending(self, pending: Option<Self>) -> Self {
        match pending {
            Some(scan @ Self::ScanToEnd { .. }) => scan,
            _ => self,
        }
    }
}

/// What the worker learned while loading; refreshes the UI-side snapshot
/// of the source's counters.
#[derive(Debug, Clone, Copy)]
pub struct LoadOutcome {
    request: LoadRequest,
    total_rows: usize,
    is_eof: bool,
}

#[derive(Debug, Clone)]
pub enum Message {
    /// Scrollable viewport changed (for both horizontal and vertical scrolling)
    ScrollTo(Viewport),
    WindowResized(window::Id, Size),
    ArrowUp,
    ArrowDown,
    PageUp,
    PageDown,
    Home,
    End,
    /// Start resizing a column (column index, x position)
    ColumnResizeStart(usize, f32),
    /// Mouse moved during column resize (x position)
    ColumnResizeMove(f32),
    /// Finished resizing column
    ColumnResizeEnd,
    /// Cursor moved; keeps the position the cell menu opens at.
    PointerMoved(Point),
    /// Open a detail window for a cell.
    OpenDetail(CellRef),
    /// Something happened in one of the detail windows.
    Detail(window::Id, DetailMessage),
    /// Write the cell a detail window shows to a file of the user's choosing.
    ///
    /// Not a [`DetailMessage`]: the value may have to be read from the data
    /// source, which the window does not hold and should not.
    SaveCell(window::Id),
    /// A window was closed; the main window closing exits the app.
    WindowClosed(window::Id),
    /// Right-click on a cell. The payload is the cell, None when it has
    /// nothing to act on.
    OpenCellMenu(Option<CellRef>),
    CloseCellMenu,
    /// Escape pressed in the given window.
    EscapePressed(window::Id),
    /// Put the value on the system clipboard and close the menu.
    CopyCell(String),
    /// A background load finished.
    Loaded(LoadOutcome),
    NoOp,
}

struct App {
    file_name: String,
    main_window: window::Id,
    /// Open detail windows, one per inspected cell value.
    details: HashMap<window::Id, CellDetail>,
    /// Shared with the load worker. The UI thread only ever try-locks it,
    /// so a slow load (e.g. from a remote file) can never freeze rendering.
    data_source: Option<SharedSource>,
    /// Snapshot taken at open; headers never change afterwards, so the
    /// view renders them without touching the data-source lock.
    headers: Vec<String>,
    /// Column layout is view state and lives here, not in the source:
    /// resize gestures and rendering must work while the worker owns
    /// the source for seconds.
    columns: Columns,
    scroll_offset: usize,
    viewport_height: f32,
    viewport_width: f32,
    error: Option<String>,
    column_resize: Option<ColumnResizeState>,
    /// Context menu over a cell, when open.
    cell_menu: Option<CellMenu>,
    /// Last known cursor position — right-press events carry no position,
    /// so the menu anchors to the position tracked here.
    pointer: Point,
    /// Snapshot of the source's counters so scroll math never needs the lock.
    total_rows: usize,
    is_eof: bool,
    /// One load runs at a time; the latest superseded request waits here.
    loading: bool,
    pending_load: Option<LoadRequest>,
}

impl App {
    fn boot() -> (Self, Task<Message>) {
        let args: Vec<String> = env::args().collect();

        // The daemon starts windowless; the main window opens here
        let (main_window, open_main) = window::open(window::Settings::default());
        let open_main = open_main.map(|_| Message::NoOp);

        if args.len() < 2 {
            return (
                Self::empty(
                    main_window,
                    String::new(),
                    Some("Usage: mesalta <file.csv|file.avro|file.parquet>".to_string()),
                ),
                open_main,
            );
        }

        let path = PathBuf::from(&args[1]);
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_lowercase());

        let result: Result<Box<dyn TableData>, Box<dyn std::error::Error>> = match extension.as_deref() {
            Some("avro") => AvroDataSource::new(&path).map(|s| Box::new(s) as Box<dyn TableData>),
            Some("parquet") | Some("pq") => {
                ParquetDataSource::new(&path).map(|s| Box::new(s) as Box<dyn TableData>)
            }
            // Default to CSV for .csv files and unknown extensions
            Some("csv") | Some(_) | None => CsvDataSource::new(&path).map(|s| Box::new(s) as Box<dyn TableData>),
        };

        match result {
            Ok(data_source) => {
                let mut app = Self::empty(main_window, file_name, None);
                app.headers = data_source.headers().to_vec();
                // Every source preloads a sample at open; it doubles as the
                // content to estimate column widths from
                let sample: Vec<Row> = (0..SAMPLE_ROWS)
                    .map_while(|i| data_source.get_row(i).cloned())
                    .collect();
                app.columns = Columns::estimate(&app.headers, &sample);
                app.total_rows = data_source.known_row_count();
                app.is_eof = data_source.is_eof();
                app.data_source = Some(Arc::new(Mutex::new(data_source)));
                (app, open_main)
            }
            Err(e) => (
                Self::empty(main_window, file_name, Some(format!("Failed to load file: {}", e))),
                open_main,
            ),
        }
    }

    fn empty(main_window: window::Id, file_name: String, error: Option<String>) -> Self {
        Self {
            file_name,
            main_window,
            details: HashMap::new(),
            data_source: None,
            headers: Vec::new(),
            columns: Columns::new(Vec::new()),
            scroll_offset: 0,
            viewport_height: 600.0,
            viewport_width: 800.0,
            error,
            column_resize: None,
            cell_menu: None,
            pointer: Point::ORIGIN,
            total_rows: 0,
            is_eof: false,
            loading: false,
            pending_load: None,
        }
    }

    fn title(&self, window: window::Id) -> String {
        if self.details.contains_key(&window) {
            return format!("Cell Value - {}", self.file_name);
        }
        if self.file_name.is_empty() {
            "Mesalta".to_string()
        } else {
            format!("Mesalta - {}", self.file_name)
        }
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        let visible_count = virtual_table::visible_row_count(self.viewport_height);

        match message {
            Message::ScrollTo(viewport) => {
                let new_offset = virtual_table::viewport_to_row_offset(&viewport, self.total_rows);
                self.scroll_offset = new_offset;
                self.request_load(LoadRequest::Rows {
                    from: new_offset,
                    up_to: new_offset + visible_count + 10,
                })
            }
            Message::WindowResized(window, size) => {
                if window == self.main_window {
                    self.viewport_height = size.height;
                    self.viewport_width = size.width;
                    // Account for container padding (10px on each side)
                    self.columns.resize((size.width - 20.0).max(0.0));
                    return Task::none();
                }
                // A detail window lays its dump out for the width it has
                match self.details.get_mut(&window) {
                    Some(detail) => detail.resized(window, size),
                    None => Task::none(),
                }
            }
            Message::ArrowUp => self.scroll_by(-1, visible_count),
            Message::ArrowDown => self.scroll_by(1, visible_count),
            Message::PageUp => self.scroll_by(-(visible_count as i32), visible_count),
            Message::PageDown => self.scroll_by(visible_count as i32, visible_count),
            Message::Home => {
                self.scroll_offset = 0;
                self.jump_to_offset(LoadRequest::Rows {
                    from: 0,
                    up_to: visible_count + 10,
                })
            }
            Message::End => self.request_load(LoadRequest::ScanToEnd { visible_count }),
            Message::ColumnResizeStart(column, x) => {
                let current_width = self.columns.widths().get(column).copied().unwrap_or(100.0);
                self.column_resize = Some(ColumnResizeState {
                    column,
                    start_x: x,
                    start_width: current_width,
                });
                Task::none()
            }
            Message::ColumnResizeMove(x) => {
                if let Some(resize_state) = &self.column_resize {
                    let delta = x - resize_state.start_x;
                    self.columns
                        .set_width(resize_state.column, resize_state.start_width + delta);
                }
                Task::none()
            }
            Message::ColumnResizeEnd => {
                self.column_resize = None;
                Task::none()
            }
            Message::PointerMoved(position) => {
                self.pointer = position;
                Task::none()
            }
            Message::OpenCellMenu(copy_value) => {
                self.cell_menu = Some(CellMenu::open(
                    self.pointer,
                    copy_value,
                    Size::new(self.viewport_width, self.viewport_height),
                ));
                Task::none()
            }
            Message::CloseCellMenu => {
                self.cell_menu = None;
                Task::none()
            }
            Message::EscapePressed(window) => {
                // Escape dismisses whatever the key was aimed at: a detail
                // window closes itself, the main window drops its cell menu
                if self.details.contains_key(&window) {
                    window::close(window)
                } else {
                    self.cell_menu = None;
                    Task::none()
                }
            }
            Message::CopyCell(value) => {
                self.cell_menu = None;
                iced::clipboard::write(value)
            }
            Message::OpenDetail(cell) => {
                self.cell_menu = None;
                // Wide enough for a full hex dump line without scrolling
                let size = Size::new(660.0, 460.0);
                let (window, open) = window::open(window::Settings {
                    size,
                    ..window::Settings::default()
                });
                let open = open.map(|_| Message::NoOp);
                let (row, column, needs_read) = (cell.row, cell.column, cell.value.needs_full_read());
                self.details.insert(window, CellDetail::new(cell));

                // The window opens right away and fills in when the bytes
                // arrive; a blob can take a while to reach the disk and back
                if needs_read {
                    Task::batch([open, self.read_cell(window, row, column)])
                } else {
                    open
                }
            }
            Message::SaveCell(window) => self.save_cell(window),
            // The window may already be closed, and a load that finishes
            // after it then has nothing to report to
            Message::Detail(window, message) => match self.details.get_mut(&window) {
                Some(detail) => detail.update(window, message),
                None => Task::none(),
            },
            Message::WindowClosed(window) => {
                if window == self.main_window {
                    // A daemon outlives its windows; closing the main
                    // window is the user quitting the app
                    iced::exit()
                } else {
                    self.details.remove(&window);
                    Task::none()
                }
            }
            Message::Loaded(outcome) => {
                self.loading = false;
                // Only a count that grew far enough to rescale the strip
                // moves the row a standing pixel offset means. Anything less
                // and re-anchoring would drag a scrolling user backwards to
                // wherever the last processed scroll event left them
                let rescaled = virtual_table::row_offset(self.scroll_offset, self.total_rows)
                    != virtual_table::row_offset(self.scroll_offset, outcome.total_rows);
                self.total_rows = outcome.total_rows;
                self.is_eof = outcome.is_eof;

                // The scan to the end is the one thing that moves the view on
                // its own, so the scrollbar has to be sent after it
                let jumped = if let LoadRequest::ScanToEnd { visible_count } = outcome.request {
                    self.scroll_offset = outcome.total_rows.saturating_sub(visible_count / 2);
                    true
                } else {
                    false
                };

                let mut tasks = Vec::new();
                if rescaled || jumped {
                    tasks.push(virtual_table::scroll_to_row(
                        self.scroll_offset,
                        self.total_rows,
                    ));
                }
                if let Some(request) = self.pending_load.take() {
                    tasks.push(self.request_load(request));
                }
                Task::batch(tasks)
            }
            Message::NoOp => Task::none(),
        }
    }

    /// Run one load at a time on a blocking worker so decoding never blocks
    /// the UI thread; a newer request supersedes any waiting one.
    fn request_load(&mut self, request: LoadRequest) -> Task<Message> {
        let Some(data) = &self.data_source else {
            return Task::none();
        };
        if self.loading {
            self.pending_load = Some(request.or_pending(self.pending_load.take()));
            return Task::none();
        }
        self.loading = true;
        let data = Arc::clone(data);
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || run_load(&data, request))
                    .await
                    .expect("load worker panicked")
            },
            Message::Loaded,
        )
    }

    /// Read one cell's content for a detail window.
    ///
    /// Runs on a blocking worker, like row loading: a blob read can take as
    /// long as a decode and neither may happen on the UI thread.
    fn read_cell(&self, window: window::Id, row: usize, column: usize) -> Task<Message> {
        let Some(data) = &self.data_source else {
            return Task::none();
        };
        let data = Arc::clone(data);
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    data_source::read_cell(&data, row, column, CellExtent::Viewable).map(Arc::new)
                })
                .await
                .expect("cell read worker panicked")
            },
            move |content| Message::Detail(window, DetailMessage::Loaded(content)),
        )
    }

    /// Write the cell a detail window shows to a file the user picks.
    ///
    /// The value is taken from wherever it is whole — the row itself, or the
    /// file for a blob the cache kept only the size of — never from the
    /// window, which holds no more than it can display.
    fn save_cell(&mut self, window: window::Id) -> Task<Message> {
        let Some(detail) = self.details.get_mut(&window) else {
            return Task::none();
        };
        let cell = detail.cell().clone();
        detail.saving();

        let source = match &self.data_source {
            Some(data) if cell.value.needs_full_read() => SaveSource::Cell {
                data: Arc::clone(data),
                row: cell.row,
                column: cell.column,
            },
            _ => SaveSource::Value(cell.value.file_bytes().into_owned()),
        };

        Task::perform(
            cell_save::save(source, cell_save::suggested_name(&self.file_name, &cell)),
            move |outcome| Message::Detail(window, DetailMessage::Saved(outcome)),
        )
    }

    fn scroll_by(&mut self, delta_rows: i32, visible_count: usize) -> Task<Message> {
        let new_offset = (self.scroll_offset as i32 + delta_rows).max(0) as usize;

        let max_offset = if self.is_eof {
            self.total_rows.saturating_sub(visible_count / 2)
        } else {
            self.total_rows
        };
        self.scroll_offset = new_offset.min(max_offset);

        self.jump_to_offset(LoadRequest::Rows {
            from: self.scroll_offset,
            up_to: self.scroll_offset + visible_count + 10,
        })
    }

    /// Load for the row the view was just moved to, and take the scrollbar
    /// with it.
    ///
    /// The keys move the view by setting `scroll_offset`, which the table
    /// renders behind a spacer of that many rows — a scrollbar left where it
    /// was would show the space above the rows instead of the rows.
    fn jump_to_offset(&mut self, request: LoadRequest) -> Task<Message> {
        Task::batch([
            virtual_table::scroll_to_row(self.scroll_offset, self.total_rows),
            self.request_load(request),
        ])
    }

    fn theme(&self, _window: window::Id) -> Theme {
        Theme::Dark
    }

    fn subscription(&self) -> Subscription<Message> {
        let keyboard_sub = keyboard::listen().map(|event| {
            match event {
                keyboard::Event::KeyPressed { key, .. } => match key {
                    Key::Named(keyboard::key::Named::ArrowUp) => Some(Message::ArrowUp),
                    Key::Named(keyboard::key::Named::ArrowDown) => Some(Message::ArrowDown),
                    Key::Named(keyboard::key::Named::PageUp) => Some(Message::PageUp),
                    Key::Named(keyboard::key::Named::PageDown) => Some(Message::PageDown),
                    Key::Named(keyboard::key::Named::Home) => Some(Message::Home),
                    Key::Named(keyboard::key::Named::End) => Some(Message::End),
                    _ => None,
                },
                _ => None,
            }
        }).map(|opt| opt.unwrap_or(Message::NoOp));

        // Escape is routed per window — which one it reached decides whether
        // it closes a detail window or the cell menu — and only the raw
        // event stream carries the window it was pressed in
        let escape_sub = event::listen_with(|event, _status, window| match event {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(keyboard::key::Named::Escape),
                ..
            }) => Some(Message::EscapePressed(window)),
            _ => None,
        });

        let resize_sub = window::resize_events()
            .map(|(window, size)| Message::WindowResized(window, size));
        let close_sub = window::close_events().map(Message::WindowClosed);

        Subscription::batch([keyboard_sub, escape_sub, resize_sub, close_sub])
    }

    fn view(&self, window: window::Id) -> Element<'_, Message> {
        if let Some(detail) = self.details.get(&window) {
            return detail.view(window);
        }

        if let Some(error) = &self.error {
            return center(
                column![text("Error").size(24), text(error)]
                    .spacing(10)
                    .align_x(iced::Alignment::Center),
            )
            .into();
        }

        let Some(data) = &self.data_source else {
            return center(text("No data loaded")).into();
        };

        if self.total_rows == 0 {
            return center(text("No data in file")).into();
        }

        let visible_count = virtual_table::visible_row_count(self.viewport_height);

        // The worker may own the source for seconds while decoding, and
        // rendering must not wait for it: rows it cannot serve appear as
        // skeletons. Swapping the table for a placeholder instead would
        // also destroy the scrollable's state and reset the scroll to 0.
        let guard = data.try_lock().ok();
        let rows = guard.as_deref().map(|source| source.as_ref());

        let table_view = virtual_table::view(
            &self.headers,
            self.columns.widths(),
            rows,
            self.scroll_offset,
            self.viewport_height,
            self.column_resize.as_ref(),
            self.total_rows,
        );

        let status_bar = virtual_table::status_bar(
            self.scroll_offset,
            visible_count,
            self.total_rows,
            self.is_eof,
        );

        // Track the pointer for menu placement, and let a click outside
        // the menu dismiss it (a no-op while no menu is open)
        let content = mouse_area(
            container(column![table_view, status_bar].spacing(0))
                .width(Fill)
                .height(Fill),
        )
        .on_move(Message::PointerMoved)
        .on_press(Message::CloseCellMenu);

        match &self.cell_menu {
            Some(menu) => stack![content, menu.overlay()].into(),
            None => content.into(),
        }
    }
}

/// Executes a load request while holding the data source lock.
/// Runs on a blocking worker thread, never on the UI thread.
fn run_load(data: &Mutex<Box<dyn TableData>>, request: LoadRequest) -> LoadOutcome {
    let mut source = data.lock().expect("data source lock poisoned");

    match request {
        LoadRequest::Rows { from, up_to } => {
            source.ensure_rows_loaded(from, up_to);
        }
        LoadRequest::ScanToEnd { visible_count } => {
            // Scan forward to discover all blocks and find the total row count
            loop {
                if source.is_eof() {
                    break;
                }
                let known = source.known_row_count();
                let loaded = source.ensure_rows_loaded(known, known + 10_000);
                // A wedged reader (e.g. persistent I/O errors) reports
                // neither progress nor EOF; don't spin on it forever
                if !loaded && source.known_row_count() == known {
                    break;
                }
            }
            let total = source.known_row_count();
            let max_offset = total.saturating_sub(visible_count / 2);
            source.ensure_rows_loaded(max_offset, max_offset + visible_count + 10);
        }
    }

    LoadOutcome {
        request,
        total_rows: source.known_row_count(),
        is_eof: source.is_eof(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cell::CellValue;

    fn app_with_open_menu() -> App {
        let mut app = App::empty(window::Id::unique(), "test.csv".to_string(), None);
        app.cell_menu = Some(CellMenu::open(
            Point::ORIGIN,
            Some(CellRef {
                row: 0,
                column: 0,
                value: CellValue::from("value"),
            }),
            Size::new(800.0, 600.0),
        ));
        app
    }

    #[test]
    fn test_paging_takes_the_scrollbar_with_it() {
        // The keys move the view by setting the offset, and the table
        // renders that many rows of empty spacer above the rows — a
        // scrollbar left where it was would show the spacer, not the rows
        let mut app = App::empty(window::Id::unique(), "test.csv".to_string(), None);
        app.total_rows = 100_000;

        let task = app.update(Message::PageDown);

        assert!(app.scroll_offset > 0);
        assert!(task.units() > 0, "nothing was sent to the scrollbar");
    }

    #[test]
    fn test_a_queued_scan_to_end_survives_newer_scrolling() {
        let scan = LoadRequest::ScanToEnd { visible_count: 30 };
        let rows = LoadRequest::Rows { from: 0, up_to: 50 };

        // The End key waits behind the load in flight; a scroll event that
        // arrives meanwhile must not erase it
        assert!(matches!(
            rows.or_pending(Some(scan)),
            LoadRequest::ScanToEnd { .. }
        ));
        assert!(matches!(
            scan.or_pending(Some(rows)),
            LoadRequest::ScanToEnd { .. }
        ));

        // Anything else, the newer request wins: it is where the view is now
        assert!(matches!(
            rows.or_pending(Some(LoadRequest::Rows { from: 900, up_to: 950 })),
            LoadRequest::Rows { from: 0, .. }
        ));
        assert!(matches!(
            rows.or_pending(None),
            LoadRequest::Rows { from: 0, .. }
        ));
    }

    #[test]
    fn test_escape_closes_cell_menu_in_main_window() {
        let mut app = app_with_open_menu();
        let main_window = app.main_window;

        let _task = app.update(Message::EscapePressed(main_window));

        assert!(app.cell_menu.is_none());
    }

    #[test]
    fn test_escape_in_detail_window_leaves_cell_menu_alone() {
        let mut app = app_with_open_menu();
        let detail = window::Id::unique();
        app.details.insert(
            detail,
            CellDetail::new(CellRef {
                row: 0,
                column: 0,
                value: CellValue::from("value"),
            }),
        );

        // The detail window closes asynchronously; what matters here is that
        // the main window's menu is not dismissed behind the user's back
        let _task = app.update(Message::EscapePressed(detail));

        assert!(app.cell_menu.is_some());
    }
}


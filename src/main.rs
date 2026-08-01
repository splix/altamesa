mod avro_source;
mod columns;
mod csv_source;
mod data_source;
mod data_view;
mod parquet_source;
mod virtual_table;

use avro_source::AvroDataSource;
use csv_source::CsvDataSource;
use data_view::TableData;
use parquet_source::ParquetDataSource;
use iced::keyboard::{self, Key};
use iced::widget::scrollable::Viewport;
use iced::widget::{center, column, container, text};
use iced::{window, Element, Fill, Size, Subscription, Task, Theme};
use std::env;
use std::path::PathBuf;

fn main() -> iced::Result {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    iced::application(App::boot, App::update, App::view)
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

#[derive(Debug, Clone)]
pub enum Message {
    /// Scrollable viewport changed (for both horizontal and vertical scrolling)
    ScrollTo(Viewport),
    WindowResized(Size),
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
    NoOp,
}

struct App {
    file_name: String,
    data_source: Option<Box<dyn TableData>>,
    scroll_offset: usize,
    viewport_height: f32,
    viewport_width: f32,
    error: Option<String>,
    column_resize: Option<ColumnResizeState>,
}

impl App {
    fn boot() -> (Self, Task<Message>) {
        let args: Vec<String> = env::args().collect();

        if args.len() < 2 {
            return (
                Self {
                    file_name: String::new(),
                    data_source: None,
                    scroll_offset: 0,
                    viewport_height: 600.0,
                    viewport_width: 800.0,
                    error: Some("Usage: mesalta <file.csv|file.avro|file.parquet>".to_string()),
                    column_resize: None,
                },
                Task::none(),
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
            Ok(data_source) => (
                Self {
                    file_name,
                    data_source: Some(data_source),
                    scroll_offset: 0,
                    viewport_height: 600.0,
                    viewport_width: 800.0,
                    error: None,
                    column_resize: None,
                },
                Task::none(),
            ),
            Err(e) => (
                Self {
                    file_name,
                    data_source: None,
                    scroll_offset: 0,
                    viewport_height: 600.0,
                    viewport_width: 800.0,
                    error: Some(format!("Failed to load file: {}", e)),
                    column_resize: None,
                },
                Task::none(),
            ),
        }
    }

    fn title(&self) -> String {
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
                let new_offset = virtual_table::viewport_to_row_offset(&viewport);
                if let Some(data_source) = &mut self.data_source {
                    data_source.ensure_rows_loaded(new_offset, new_offset + visible_count + 10);
                }
                self.scroll_offset = new_offset;
            }
            Message::WindowResized(size) => {
                self.viewport_height = size.height;
                self.viewport_width = size.width;
                if let Some(data_source) = &mut self.data_source {
                    // Account for container padding (10px on each side)
                    let table_width = (size.width - 20.0).max(0.0);
                    data_source.columns_mut().resize(table_width);
                }
            }
            Message::ArrowUp => {
                self.scroll_by(-1, visible_count);
            }
            Message::ArrowDown => {
                self.scroll_by(1, visible_count);
            }
            Message::PageUp => {
                self.scroll_by(-(visible_count as i32), visible_count);
            }
            Message::PageDown => {
                self.scroll_by(visible_count as i32, visible_count);
            }
            Message::Home => {
                if let Some(data_source) = &mut self.data_source {
                    data_source.ensure_rows_loaded(0, visible_count + 10);
                }
                self.scroll_offset = 0;
            }
            Message::End => {
                if let Some(data_source) = &mut self.data_source {
                    // Scan forward to discover all blocks and find the total row count
                    while !data_source.is_eof() {
                        let known = data_source.known_row_count();
                        data_source.ensure_rows_loaded(known, known + 10000);
                    }
                    let total = data_source.known_row_count();
                    let max_offset = total.saturating_sub(visible_count / 2);
                    // Sources that know the total upfront (Parquet) skip the
                    // scan above, so the tail may not be cached yet. Clamp to
                    // the total: requesting past it would fail the sources'
                    // already-cached check and force a reload on every press
                    data_source.ensure_rows_loaded(max_offset, total.min(max_offset + visible_count + 10));
                    self.scroll_offset = max_offset;
                }
            }
            Message::ColumnResizeStart(column, x) => {
                if let Some(data_source) = &self.data_source {
                    let current_width = data_source.columns().widths().get(column).copied().unwrap_or(100.0);
                    self.column_resize = Some(ColumnResizeState {
                        column,
                        start_x: x,
                        start_width: current_width,
                    });
                }
            }
            Message::ColumnResizeMove(x) => {
                if let Some(resize_state) = &self.column_resize {
                    let delta = x - resize_state.start_x;
                    let new_width = resize_state.start_width + delta;
                    if let Some(data_source) = &mut self.data_source {
                        data_source.columns_mut().set_width(resize_state.column, new_width);
                    }
                }
            }
            Message::ColumnResizeEnd => {
                self.column_resize = None;
            }
            Message::NoOp => {}
        }

        Task::none()
    }

    fn scroll_by(&mut self, delta_rows: i32, visible_count: usize) {
        let new_offset = (self.scroll_offset as i32 + delta_rows).max(0) as usize;

        if let Some(data_source) = &mut self.data_source {
            data_source.ensure_rows_loaded(new_offset, new_offset + visible_count + 10);

            let max_offset = if data_source.is_eof() {
                data_source.known_row_count().saturating_sub(visible_count / 2)
            } else {
                data_source.known_row_count()
            };

            self.scroll_offset = new_offset.min(max_offset);
        }
    }

    fn theme(&self) -> Theme {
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

        let resize_sub = window::resize_events()
            .map(|(_id, size)| Message::WindowResized(size));

        Subscription::batch([keyboard_sub, resize_sub])
    }

    fn view(&self) -> Element<'_, Message> {
        if let Some(error) = &self.error {
            return center(
                column![text("Error").size(24), text(error)]
                    .spacing(10)
                    .align_x(iced::Alignment::Center),
            )
            .into();
        }

        let Some(data_source) = &self.data_source else {
            return center(text("No data loaded")).into();
        };

        if data_source.known_row_count() == 0 {
            return center(text("No data in file")).into();
        }

        let visible_count = virtual_table::visible_row_count(self.viewport_height);
        let total_rows = data_source.known_row_count();

        // Build the table view
        let table_view = virtual_table::view(
            data_source.as_ref(),
            self.scroll_offset,
            self.viewport_height,
            self.column_resize.as_ref(),
            total_rows,
        );

        // Build status bar
        let status_bar = virtual_table::status_bar(self.scroll_offset, visible_count, data_source.as_ref());

        // Combine table and status bar
        container(column![table_view, status_bar].spacing(0))
            .width(Fill)
            .height(Fill)
            .into()
    }
}

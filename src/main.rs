mod columns;
mod csv_source;
mod data_source;
mod data_view;
mod virtual_table;

use csv_source::CsvDataSource;
use data_view::TableData;
use iced::keyboard::{self, Key};
use iced::mouse::ScrollDelta;
use iced::widget::{center, column, container, text};
use iced::{window, Element, Fill, Size, Subscription, Task, Theme};
use std::env;
use std::path::PathBuf;

fn main() -> iced::Result {
    iced::application(App::boot, App::update, App::view)
        .title(App::title)
        .theme(App::theme)
        .subscription(App::subscription)
        .run()
}

#[derive(Debug, Clone)]
pub enum Message {
    Scroll(ScrollDelta),
    WindowResized(Size),
    ArrowUp,
    ArrowDown,
    PageUp,
    PageDown,
    Home,
    End,
    NoOp,
}

struct App {
    file_name: String,
    data_source: Option<Box<dyn TableData>>,
    scroll_offset: usize,
    viewport_height: f32,
    viewport_width: f32,
    error: Option<String>,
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
                    error: Some("Usage: mesalta <csv_file>".to_string()),
                },
                Task::none(),
            );
        }

        let path = PathBuf::from(&args[1]);
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        match CsvDataSource::new(&path) {
            Ok(data_source) => (
                Self {
                    file_name,
                    data_source: Some(Box::new(data_source)),
                    scroll_offset: 0,
                    viewport_height: 600.0,
                    viewport_width: 800.0,
                    error: None,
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
                    error: Some(format!("Failed to load CSV: {}", e)),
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
            Message::Scroll(delta) => {
                let scroll_lines = match delta {
                    ScrollDelta::Lines { y, .. } => -y as i32 * 3, // 3 rows per scroll line
                    ScrollDelta::Pixels { y, .. } => (-y / virtual_table::ROW_HEIGHT) as i32,
                };
                self.scroll_by(scroll_lines, visible_count);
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
                self.scroll_offset = 0;
            }
            Message::End => {
                if let Some(data_source) = &mut self.data_source {
                    // Load all remaining rows to find the end
                    while !data_source.is_eof() {
                        data_source.ensure_rows_loaded(data_source.known_row_count() + 10000);
                    }
                    let max_offset = data_source.known_row_count().saturating_sub(visible_count / 2);
                    self.scroll_offset = max_offset;
                }
            }
            Message::NoOp => {}
        }

        Task::none()
    }

    fn scroll_by(&mut self, delta_rows: i32, visible_count: usize) {
        let new_offset = (self.scroll_offset as i32 + delta_rows).max(0) as usize;

        if let Some(data_source) = &mut self.data_source {
            let needed_rows = new_offset + visible_count + 10;
            data_source.ensure_rows_loaded(needed_rows);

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
            return center(text("No data in CSV file")).into();
        }

        let visible_count = virtual_table::visible_row_count(self.viewport_height);

        // Build the table view
        let table_view = virtual_table::view(data_source.as_ref(), self.scroll_offset, self.viewport_height);

        // Build status bar
        let status_bar = virtual_table::status_bar(self.scroll_offset, visible_count, data_source.as_ref());

        // Combine table and status bar
        container(column![table_view, status_bar].spacing(0))
            .width(Fill)
            .height(Fill)
            .into()
    }
}

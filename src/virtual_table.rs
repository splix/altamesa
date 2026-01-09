use crate::data_source::DataSource;
use crate::Message;
use iced::widget::{column, container, mouse_area, text, Column, Row};
use iced::widget::text::Wrapping;
use iced::{Background, Border, Color, Element, Fill, Length, Theme};

pub const ROW_HEIGHT: f32 = 24.0;
const HEADER_HEIGHT: f32 = 28.0;
const VISIBLE_BUFFER: usize = 5; // Extra rows to render above/below viewport

/// Calculates the number of visible rows based on viewport height
pub fn visible_row_count(viewport_height: f32) -> usize {
    ((viewport_height - HEADER_HEIGHT) / ROW_HEIGHT).ceil() as usize + VISIBLE_BUFFER
}

/// Creates the virtual table view
pub fn view<'a>(
    data_source: &'a dyn DataSource,
    scroll_offset: usize,
    viewport_height: f32,
) -> Element<'a, Message> {
    let headers = data_source.headers();
    let column_widths = data_source.column_widths();

    // Build header row
    let header_row = build_header_row(headers, column_widths);

    // Calculate visible range
    let visible_count = visible_row_count(viewport_height);
    let start_row = scroll_offset;
    let end_row = start_row + visible_count;

    // Build data rows
    let data_rows = build_data_rows(data_source, start_row, end_row, column_widths);

    // Combine into table
    let table_content: Element<'a, Message> = column![header_row, data_rows]
        .spacing(0)
        .width(Fill)
        .into();

    // Wrap in mouse_area for scroll handling
    let scrollable_area = mouse_area(table_content)
        .on_scroll(Message::Scroll);

    // Container for the table
    container(scrollable_area)
        .width(Fill)
        .height(Fill)
        .padding(10)
        .into()
}

fn build_header_row<'a>(headers: &[String], column_widths: &[f32]) -> Element<'a, Message> {
    let cells: Vec<Element<'a, Message>> = headers
        .iter()
        .enumerate()
        .map(|(i, header)| {
            let width = column_widths.get(i).copied().unwrap_or(100.0);
            let header_text = header.clone();
            container(text(header_text).size(14).wrapping(Wrapping::None))
                .width(Length::Fixed(width))
                .height(Length::Fixed(HEADER_HEIGHT))
                .padding([4, 8])
                .clip(true)
                .style(|_theme: &Theme| container::Style {
                    background: Some(Background::Color(Color::from_rgb(0.2, 0.2, 0.25))),
                    border: Border {
                        color: Color::from_rgb(0.3, 0.3, 0.35),
                        width: 1.0,
                        radius: 0.0.into(),
                    },
                    ..Default::default()
                })
                .into()
        })
        .collect();

    Row::from_vec(cells).spacing(0).into()
}

fn build_data_rows<'a>(
    data_source: &'a dyn DataSource,
    start_row: usize,
    end_row: usize,
    column_widths: &[f32],
) -> Element<'a, Message> {
    let mut rows_vec: Vec<Element<'a, Message>> = Vec::new();

    for row_idx in start_row..end_row {
        if let Some(row_data) = data_source.get_row(row_idx) {
            let is_even = row_idx % 2 == 0;
            let row_element = build_data_row(row_data, column_widths, is_even);
            rows_vec.push(row_element);
        }
    }

    Column::from_vec(rows_vec).spacing(0).into()
}

fn build_data_row<'a>(
    row_data: &'a [String],
    column_widths: &[f32],
    is_even: bool,
) -> Element<'a, Message> {
    let bg_color = if is_even {
        Color::from_rgb(0.12, 0.12, 0.14)
    } else {
        Color::from_rgb(0.15, 0.15, 0.17)
    };

    let cells: Vec<Element<'a, Message>> = row_data
        .iter()
        .enumerate()
        .map(|(i, cell_value)| {
            let width = column_widths.get(i).copied().unwrap_or(100.0);
            container(text(cell_value).size(13).wrapping(Wrapping::None))
                .width(Length::Fixed(width))
                .height(Length::Fixed(ROW_HEIGHT))
                .padding([2, 8])
                .clip(true)
                .style(move |_theme: &Theme| container::Style {
                    background: Some(Background::Color(bg_color)),
                    border: Border {
                        color: Color::from_rgb(0.2, 0.2, 0.22),
                        width: 0.5,
                        radius: 0.0.into(),
                    },
                    ..Default::default()
                })
                .into()
        })
        .collect();

    Row::from_vec(cells).spacing(0).into()
}

/// Builds a status bar showing current position
pub fn status_bar<'a>(
    scroll_offset: usize,
    visible_count: usize,
    data_source: &dyn DataSource,
) -> Element<'a, Message> {
    let known_rows = data_source.known_row_count();
    let end_row = (scroll_offset + visible_count).min(known_rows);

    let status_text = if data_source.is_eof() {
        format!(
            "Rows {}-{} of {}",
            scroll_offset + 1,
            end_row,
            known_rows
        )
    } else {
        format!(
            "Rows {}-{} of {}+",
            scroll_offset + 1,
            end_row,
            known_rows
        )
    };

    container(text(status_text).size(12))
        .padding([4, 10])
        .style(|_theme: &Theme| container::Style {
            background: Some(Background::Color(Color::from_rgb(0.15, 0.15, 0.17))),
            ..Default::default()
        })
        .width(Fill)
        .into()
}

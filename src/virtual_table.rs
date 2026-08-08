use crate::cell::{CellBytes, CellValue};
use crate::data_source::TableData;
use crate::{ColumnResizeState, Message};
use iced::mouse::Cursor;
use iced::widget::canvas::{Canvas, Frame, Geometry, Path, Program};
use iced::widget::scrollable::{Direction, Scrollbar, Viewport};
use iced::widget::text::Wrapping;
use iced::widget::{column, container, mouse_area, scrollable, text, Action, Column, Row};
use iced::alignment::{Horizontal, Vertical};
use iced::{Background, Border, Color, Element, Event, Fill, Font, Length, Point, Rectangle, Renderer, Size, Theme};

pub const ROW_HEIGHT: f32 = 24.0;
const HEADER_HEIGHT: f32 = 28.0;
const VISIBLE_BUFFER: usize = 5; // Extra rows to render above/below viewport
const RESIZE_HANDLE_WIDTH: f32 = 8.0; // Width of the resize hit area

/// Iced layout runs on f32, which keeps sub-pixel precision only up to
/// 2^23 (~8.4M px, ~350k rows); beyond that scroll offsets would quantize
/// and wheel steps stop registering. Larger tables therefore compress the
/// scroll strip to this height and map scrollbar position to rows
/// proportionally, computed in f64 which stays exact for any realistic
/// row count.
const MAX_VIRTUAL_HEIGHT: f64 = 8_388_608.0;

/// Real content pixels per virtual scroll pixel (1.0 for small tables).
fn compression_ratio(total_rows: usize) -> f64 {
    let content_height = total_rows as f64 * ROW_HEIGHT as f64;
    (content_height / MAX_VIRTUAL_HEIGHT).max(1.0)
}

/// Height of the virtual scroll strip for the whole table.
fn virtual_height(total_rows: usize) -> f32 {
    (total_rows as f64 * ROW_HEIGHT as f64 / compression_ratio(total_rows)) as f32
}

/// Virtual y position of a row's top edge.
fn row_to_virtual_y(row: usize, total_rows: usize) -> f32 {
    (row as f64 * ROW_HEIGHT as f64 / compression_ratio(total_rows)) as f32
}

fn virtual_y_to_row(y: f64, total_rows: usize) -> usize {
    (y * compression_ratio(total_rows) / ROW_HEIGHT as f64).floor() as usize
}

/// Calculates the number of visible rows based on viewport height
pub fn visible_row_count(viewport_height: f32) -> usize {
    ((viewport_height - HEADER_HEIGHT) / ROW_HEIGHT).ceil() as usize + VISIBLE_BUFFER
}

/// Creates the virtual table view.
/// `rows` is None while the load worker owns the data source; every visible
/// cell then renders as a skeleton.
pub fn view(
    headers: &[String],
    column_widths: &[f32],
    rows: Option<&dyn TableData>,
    scroll_offset: usize,
    viewport_height: f32,
    resize_state: Option<&ColumnResizeState>,
    total_rows: usize,
) -> Element<'static, Message> {
    // Calculate total table width
    let table_width: f32 = column_widths.iter().sum();

    // Calculate total content height for virtual scrolling (data rows only)
    let data_area_height = viewport_height - HEADER_HEIGHT - 20.0; // subtract header and padding
    let total_content_height = virtual_height(total_rows);

    // Build header row with resize handles
    let header_row = build_header_row(headers, column_widths, resize_state);

    // Calculate visible range
    let visible_count = visible_row_count(viewport_height);
    let start_row = scroll_offset.min(total_rows);
    let end_row = (start_row + visible_count).min(total_rows);

    // Build data rows
    let data_rows = build_data_rows(rows, start_row, end_row, column_widths);

    // Add top padding to position rows correctly based on scroll offset
    let top_padding = row_to_virtual_y(scroll_offset, total_rows);

    // Create a spacer for the content above visible rows
    let top_spacer = container(text(""))
        .height(Length::Fixed(top_padding))
        .width(Length::Fixed(table_width));

    // Create a spacer for the content below visible rows
    let rendered_height = end_row.saturating_sub(start_row) as f32 * ROW_HEIGHT;
    let bottom_padding = (total_content_height - top_padding - rendered_height).max(0.0);
    let bottom_spacer = container(text(""))
        .height(Length::Fixed(bottom_padding))
        .width(Length::Fixed(table_width));

    // Data rows with spacers for virtual scrolling (vertical only)
    let data_content: Element<'static, Message> = column![top_spacer, data_rows, bottom_spacer]
        .spacing(0)
        .width(Length::Fixed(table_width))
        .height(Length::Fixed(total_content_height))
        .into();

    // Vertical scrollable for data rows only
    let vertical_scroll = scrollable(data_content)
        .direction(Direction::Vertical(Scrollbar::default()))
        .on_scroll(|viewport| Message::ScrollTo(viewport))
        .width(Length::Fixed(table_width))
        .height(Length::Fixed(data_area_height.max(100.0)));

    // Combine header and vertically scrollable data
    let table_column: Element<'static, Message> = column![header_row, vertical_scroll]
        .spacing(0)
        .width(Length::Fixed(table_width))
        .into();

    // Horizontal scrollable wraps both header and data so they scroll together
    let horizontal_scroll = scrollable(table_column)
        .direction(Direction::Horizontal(Scrollbar::default()))
        .width(Fill)
        .height(Fill);

    // Container for the table with padding
    container(horizontal_scroll)
        .width(Fill)
        .height(Fill)
        .padding(10)
        .into()
}

/// Converts a scroll viewport to a row offset
pub fn viewport_to_row_offset(viewport: &Viewport, total_rows: usize) -> usize {
    let y_offset = viewport.absolute_offset().y.max(0.0) as f64;
    virtual_y_to_row(y_offset, total_rows)
}

fn build_header_row(
    headers: &[String],
    column_widths: &[f32],
    resize_state: Option<&ColumnResizeState>,
) -> Element<'static, Message> {
    let is_resizing = resize_state.is_some();

    let cells: Vec<Element<'static, Message>> = headers
        .iter()
        .enumerate()
        .map(|(i, header)| {
            let width = column_widths.get(i).copied().unwrap_or(100.0);
            build_header_cell(i, header.clone(), width, is_resizing)
        })
        .collect();

    Row::from_vec(cells).spacing(0).into()
}

fn build_header_cell(
    index: usize,
    header_text: String,
    width: f32,
    is_resizing: bool,
) -> Element<'static, Message> {
    // Header text container (takes most of the width)
    let text_width = (width - RESIZE_HANDLE_WIDTH).max(20.0);
    let text_container = container(text(header_text).size(14).wrapping(Wrapping::None))
        .width(Length::Fixed(text_width))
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
        });

    // Resize handle on the right edge
    let handle = Canvas::new(ResizeHandle { index, is_resizing })
        .width(Length::Fixed(RESIZE_HANDLE_WIDTH))
        .height(Length::Fixed(HEADER_HEIGHT));

    Row::new()
        .push(text_container)
        .push(handle)
        .spacing(0)
        .into()
}

/// Canvas widget for the resize handle that captures mouse events
struct ResizeHandle {
    index: usize,
    is_resizing: bool,
}

impl Program<Message> for ResizeHandle {
    type State = ResizeHandleState;

    fn draw(
        &self,
        state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());

        // Always draw the background to match header
        let bg = Path::rectangle(Point::ORIGIN, bounds.size());
        frame.fill(&bg, Color::from_rgb(0.2, 0.2, 0.25));

        // Draw the indicator line when hovered or resizing
        if state.hovered || self.is_resizing {
            let line = Path::rectangle(
                Point::new(bounds.width / 2.0 - 1.0, 4.0),
                Size::new(2.0, bounds.height - 8.0),
            );
            frame.fill(&line, Color::from_rgb(0.6, 0.6, 0.7));
        }

        vec![frame.into_geometry()]
    }

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: Cursor,
    ) -> Option<Action<Message>> {
        let cursor_position = cursor.position_in(bounds);

        match event {
            Event::Mouse(mouse_event) => match mouse_event {
                iced::mouse::Event::CursorMoved { .. } => {
                    let was_hovered = state.hovered;
                    state.hovered = cursor_position.is_some();

                    // If we're resizing, emit move events
                    if self.is_resizing {
                        if let Some(pos) = cursor.position() {
                            return Some(Action::publish(Message::ColumnResizeMove(pos.x)));
                        }
                    }

                    if was_hovered != state.hovered {
                        return Some(Action::request_redraw());
                    }
                    None
                }
                iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left) => {
                    if cursor_position.is_some() {
                        if let Some(pos) = cursor.position() {
                            state.dragging = true;
                            return Some(Action::publish(Message::ColumnResizeStart(
                                self.index, pos.x,
                            )));
                        }
                    }
                    None
                }
                iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left) => {
                    if state.dragging || self.is_resizing {
                        state.dragging = false;
                        return Some(Action::publish(Message::ColumnResizeEnd));
                    }
                    None
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn mouse_interaction(
        &self,
        _state: &Self::State,
        bounds: Rectangle,
        cursor: Cursor,
    ) -> iced::mouse::Interaction {
        if cursor.is_over(bounds) || self.is_resizing {
            iced::mouse::Interaction::ResizingHorizontally
        } else {
            iced::mouse::Interaction::default()
        }
    }
}

#[derive(Default)]
struct ResizeHandleState {
    hovered: bool,
    dragging: bool,
}

fn build_data_rows(
    rows: Option<&dyn TableData>,
    start_row: usize,
    end_row: usize,
    column_widths: &[f32],
) -> Element<'static, Message> {
    let mut rows_vec: Vec<Element<'static, Message>> = Vec::new();

    // Rows the source cannot serve yet still render — as skeletons — so
    // the scroll strip keeps its height and the scrollable its state
    // while the worker loads
    let pending_row: Vec<CellValue> = vec![CellValue::Pending; column_widths.len()];

    for row_idx in start_row..end_row {
        let row_data = rows
            .and_then(|source| source.get_row(row_idx))
            .map(|row| row.as_slice())
            .unwrap_or(&pending_row);
        rows_vec.push(build_data_row(row_data, column_widths, row_idx % 2 == 0));
    }

    Column::from_vec(rows_vec).spacing(0).into()
}

fn build_data_row(
    row_data: &[CellValue],
    column_widths: &[f32],
    is_even: bool,
) -> Element<'static, Message> {
    let bg_color = if is_even {
        Color::from_rgb(0.12, 0.12, 0.14)
    } else {
        Color::from_rgb(0.15, 0.15, 0.17)
    };

    // Cells own their text: the caller renders from a briefly-held lock on
    // the data source, so the returned tree cannot borrow from it
    let cells: Vec<Element<'static, Message>> = row_data
        .iter()
        .enumerate()
        .map(|(i, cell_value)| {
            let width = column_widths.get(i).copied().unwrap_or(100.0);
            // Hex is read digit-by-digit and compared across rows (hashes,
            // UUIDs), which only works when the digits line up
            let font = match cell_value {
                CellValue::Bytes(CellBytes::Inline(_)) => Font::MONOSPACE,
                _ => Font::default(),
            };
            // Numbers are compared by magnitude across rows, so the ones
            // place must line up
            let align = match cell_value {
                CellValue::Number(_) => Horizontal::Right,
                _ => Horizontal::Left,
            };
            let content: Element<'static, Message> = match cell_value {
                CellValue::Pending => skeleton_bar(width),
                _ => text(cell_value.to_string())
                    .font(font)
                    .size(13)
                    .wrapping(Wrapping::None)
                    .into(),
            };
            let cell = container(content)
                .align_x(align)
                .align_y(Vertical::Center)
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
                });
            let value = cell_value.clipboard_text();
            // A left press here is consumed by the double-click detector, so
            // the dismiss handler behind the table never sees it — the cell
            // has to close the menu itself
            let mut area = mouse_area(cell)
                .on_press(Message::CloseCellMenu)
                .on_right_press(Message::OpenCellMenu(value.clone()));
            // Cells with nothing to show (empty, still loading, size-only
            // binary) open no detail window, same as the disabled menu item
            if let Some(value) = value {
                area = area.on_double_click(Message::OpenDetail(value));
            }
            area.into()
        })
        .collect();

    Row::from_vec(cells).spacing(0).into()
}

/// A soft placeholder bar shown while a cell's value is still loading, so
/// the table keeps its shape instead of blanking or stalling.
fn skeleton_bar(cell_width: f32) -> Element<'static, Message> {
    // Fill most of the cell, but read as a placeholder — not as a value
    let bar_width = ((cell_width - 16.0) * 0.6).max(16.0);
    container(text(""))
        .width(Length::Fixed(bar_width))
        .height(Length::Fixed(10.0))
        .style(|_theme: &Theme| container::Style {
            background: Some(Background::Color(Color::from_rgb(0.25, 0.25, 0.29))),
            border: Border {
                radius: 5.0.into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .into()
}

/// Builds a status bar showing current position
pub fn status_bar(
    scroll_offset: usize,
    visible_count: usize,
    total_rows: usize,
    is_eof: bool,
) -> Element<'static, Message> {
    let end_row = (scroll_offset + visible_count).min(total_rows);

    let status_text = if is_eof {
        format!("Rows {}-{} of {}", scroll_offset + 1, end_row, total_rows)
    } else {
        format!("Rows {}-{} of {}+", scroll_offset + 1, end_row, total_rows)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_small_table_maps_one_to_one() {
        // Below the compression threshold the math must match plain
        // row-times-height pixels exactly
        assert_eq!(compression_ratio(1_000), 1.0);
        assert_eq!(virtual_height(1_000), 24_000.0);
        assert_eq!(row_to_virtual_y(500, 1_000), 12_000.0);
        assert_eq!(virtual_y_to_row(12_000.0, 1_000), 500);
    }

    #[test]
    fn test_large_table_compresses() {
        let total = 100_000_000;
        assert!(compression_ratio(total) > 1.0);
        assert!(virtual_height(total) <= MAX_VIRTUAL_HEIGHT as f32);
    }

    #[test]
    fn test_large_table_round_trip() {
        let total = 100_000_000;
        // One virtual pixel covers this many rows; mapping cannot be more
        // precise than that
        let rows_per_pixel = (compression_ratio(total) / ROW_HEIGHT as f64).ceil() as usize;

        for row in [0usize, 1_000, 16_777_216, 50_000_000, total - 1] {
            let y = row_to_virtual_y(row, total);
            let back = virtual_y_to_row(y as f64, total);
            assert!(
                back.abs_diff(row) <= rows_per_pixel,
                "row {} mapped to {} (allowed error {})",
                row,
                back,
                rows_per_pixel
            );
        }
    }

    #[test]
    fn test_scroll_to_bottom_reaches_last_rows() {
        let total = 100_000_000;
        let bottom = virtual_height(total) as f64;
        let row = virtual_y_to_row(bottom, total);
        assert!(row >= total - 1);
    }
}

use crate::data_view::TableData;
use crate::{ColumnResizeState, Message};
use iced::mouse::Cursor;
use iced::widget::canvas::{Canvas, Frame, Geometry, Path, Program};
use iced::widget::scrollable::{Direction, Scrollbar, Viewport};
use iced::widget::text::Wrapping;
use iced::widget::{column, container, scrollable, text, Action, Column, Row};
use iced::{Background, Border, Color, Element, Event, Fill, Length, Point, Rectangle, Renderer, Size, Theme};

pub const ROW_HEIGHT: f32 = 24.0;
const HEADER_HEIGHT: f32 = 28.0;
const VISIBLE_BUFFER: usize = 5; // Extra rows to render above/below viewport
const RESIZE_HANDLE_WIDTH: f32 = 8.0; // Width of the resize hit area

/// Calculates the number of visible rows based on viewport height
pub fn visible_row_count(viewport_height: f32) -> usize {
    ((viewport_height - HEADER_HEIGHT) / ROW_HEIGHT).ceil() as usize + VISIBLE_BUFFER
}

/// Creates the virtual table view
pub fn view<'a>(
    data: &'a dyn TableData,
    scroll_offset: usize,
    viewport_height: f32,
    resize_state: Option<&ColumnResizeState>,
    total_rows: usize,
) -> Element<'a, Message> {
    let headers = data.headers();
    let column_widths = data.columns().widths();

    // Calculate total table width
    let table_width: f32 = column_widths.iter().sum();

    // Calculate total content height for virtual scrolling (data rows only)
    let data_area_height = viewport_height - HEADER_HEIGHT - 20.0; // subtract header and padding
    let total_content_height = total_rows as f32 * ROW_HEIGHT;

    // Build header row with resize handles
    let header_row = build_header_row(headers, column_widths, resize_state);

    // Calculate visible range
    let visible_count = visible_row_count(viewport_height);
    let start_row = scroll_offset;
    let end_row = start_row + visible_count;

    // Build data rows
    let data_rows = build_data_rows(data, start_row, end_row, column_widths);

    // Add top padding to position rows correctly based on scroll offset
    let top_padding = scroll_offset as f32 * ROW_HEIGHT;

    // Create a spacer for the content above visible rows
    let top_spacer = container(text(""))
        .height(Length::Fixed(top_padding))
        .width(Length::Fixed(table_width));

    // Create a spacer for the content below visible rows
    let bottom_rows = total_rows.saturating_sub(end_row);
    let bottom_padding = bottom_rows as f32 * ROW_HEIGHT;
    let bottom_spacer = container(text(""))
        .height(Length::Fixed(bottom_padding))
        .width(Length::Fixed(table_width));

    // Data rows with spacers for virtual scrolling (vertical only)
    let data_content: Element<'a, Message> = column![top_spacer, data_rows, bottom_spacer]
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
    let table_column: Element<'a, Message> = column![header_row, vertical_scroll]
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
pub fn viewport_to_row_offset(viewport: &Viewport) -> usize {
    let y_offset = viewport.absolute_offset().y;
    (y_offset / ROW_HEIGHT).floor() as usize
}

fn build_header_row<'a>(
    headers: &[String],
    column_widths: &[f32],
    resize_state: Option<&ColumnResizeState>,
) -> Element<'a, Message> {
    let is_resizing = resize_state.is_some();

    let cells: Vec<Element<'a, Message>> = headers
        .iter()
        .enumerate()
        .map(|(i, header)| {
            let width = column_widths.get(i).copied().unwrap_or(100.0);
            build_header_cell(i, header.clone(), width, is_resizing)
        })
        .collect();

    Row::from_vec(cells).spacing(0).into()
}

fn build_header_cell<'a>(
    index: usize,
    header_text: String,
    width: f32,
    is_resizing: bool,
) -> Element<'a, Message> {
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

fn build_data_rows<'a>(
    data: &'a dyn TableData,
    start_row: usize,
    end_row: usize,
    column_widths: &[f32],
) -> Element<'a, Message> {
    let mut rows_vec: Vec<Element<'a, Message>> = Vec::new();

    for row_idx in start_row..end_row {
        if let Some(row_data) = data.get_row(row_idx) {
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
    data: &dyn TableData,
) -> Element<'a, Message> {
    let known_rows = data.known_row_count();
    let end_row = (scroll_offset + visible_count).min(known_rows);

    let status_text = if data.is_eof() {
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

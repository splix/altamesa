use crate::cell::CellRef;
use crate::Message;
use iced::widget::{button, column, container, text};
use iced::{Background, Border, Color, Element, Length, Padding, Point, Size};

const MENU_WIDTH: f32 = 160.0;
/// Height of the menu box; grows when items are added.
const MENU_HEIGHT: f32 = 60.0;
/// Gap kept between the menu and the window edge.
const EDGE_MARGIN: f32 = 4.0;

/// Context menu opened by right-clicking a table cell.
pub struct CellMenu {
    /// Top-left corner of the menu, in window coordinates.
    position: Point,
    /// The cell acted on; None renders Copy and Details disabled — the cell
    /// has nothing real to show or put on the clipboard.
    cell: Option<CellRef>,
}

impl CellMenu {
    /// Open at the pointer, shifted when needed so the menu stays inside
    /// the window instead of clipping at the right/bottom edges.
    pub fn open(pointer: Point, cell: Option<CellRef>, window: Size) -> Self {
        let position = Point::new(
            pointer
                .x
                .min(window.width - MENU_WIDTH - EDGE_MARGIN)
                .max(0.0),
            pointer
                .y
                .min(window.height - MENU_HEIGHT - EDGE_MARGIN)
                .max(0.0),
        );
        Self { position, cell }
    }

    /// The menu as a full-window layer to put on top of the table.
    /// Everything outside the menu box lets events fall through, so a
    /// click elsewhere reaches the dismiss handler underneath.
    pub fn overlay(&self) -> Element<'static, Message> {
        // Copy takes what is in memory, so a blob the cache kept only the
        // size of has nothing to give — Details reads it from the file
        let copy = menu_item(
            "Copy",
            self.cell
                .as_ref()
                .and_then(|cell| cell.value.clipboard_text())
                .map(Message::CopyCell),
        );
        let details = menu_item("Details…", self.cell.clone().map(Message::OpenDetail));

        let menu_box = container(column![copy, details])
            .width(Length::Fixed(MENU_WIDTH))
            .padding(2)
            .style(|_theme| container::Style {
                background: Some(Background::Color(Color::from_rgb(0.17, 0.17, 0.21))),
                border: Border {
                    color: Color::from_rgb(0.35, 0.35, 0.40),
                    width: 1.0,
                    radius: 4.0.into(),
                },
                ..Default::default()
            });

        container(menu_box)
            .padding(Padding {
                top: self.position.y,
                left: self.position.x,
                right: 0.0,
                bottom: 0.0,
            })
            .into()
    }
}

fn menu_item(label: &'static str, on_press: Option<Message>) -> Element<'static, Message> {
    let mut item = button(text(label).size(13))
        .width(Length::Fill)
        .padding([4, 10])
        .style(|_theme, status| menu_item_style(status));
    if let Some(message) = on_press {
        item = item.on_press(message);
    }
    item.into()
}

fn menu_item_style(status: button::Status) -> button::Style {
    let base = button::Style {
        background: None,
        text_color: Color::from_rgb(0.90, 0.90, 0.92),
        border: Border {
            radius: 3.0.into(),
            ..Default::default()
        },
        ..Default::default()
    };
    match status {
        button::Status::Hovered | button::Status::Pressed => button::Style {
            background: Some(Background::Color(Color::from_rgb(0.28, 0.30, 0.38))),
            ..base
        },
        button::Status::Disabled => button::Style {
            text_color: Color::from_rgb(0.50, 0.50, 0.55),
            ..base
        },
        button::Status::Active => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_menu_opens_at_pointer() {
        let menu = CellMenu::open(Point::new(100.0, 200.0), None, Size::new(800.0, 600.0));
        assert_eq!(menu.position, Point::new(100.0, 200.0));
    }

    #[test]
    fn test_menu_clamped_to_window_edges() {
        let menu = CellMenu::open(Point::new(790.0, 590.0), None, Size::new(800.0, 600.0));
        assert!(menu.position.x + MENU_WIDTH + EDGE_MARGIN <= 800.0);
        assert!(menu.position.y + MENU_HEIGHT + EDGE_MARGIN <= 600.0);
    }
}

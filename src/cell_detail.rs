use crate::Message;
use iced::widget::{button, column, container, row, scrollable, text};
use iced::alignment::Horizontal;
use iced::{Background, Border, Color, Element, Fill, Theme};

/// Detail window for a single cell value.
///
/// Built as a tabbed view even though only the full-text tab exists today:
/// more projections of the same value (hex dump, parsed JSON, …) are
/// expected to land as sibling tabs.
pub struct CellDetail {
    value: String,
}

impl CellDetail {
    pub fn new(value: String) -> Self {
        Self { value }
    }

    pub fn view(&self) -> Element<'_, Message> {
        let tabs = row![active_tab("Text")].spacing(2);

        // Wrapped multiline text with a scrollbar: the whole point of the
        // window is values far longer than a table cell
        let value_area = scrollable(
            container(text(&self.value).size(14))
                .width(Fill)
                .padding(10),
        )
        .height(Fill);

        let actions = container(
            button(text("Copy").size(13))
                .on_press(Message::CopyCell(self.value.clone()))
                .padding([6, 16]),
        )
        .width(Fill)
        .align_x(Horizontal::Right)
        .padding(8);

        column![container(tabs).padding([6, 8]), value_area, actions].into()
    }
}

/// The currently selected tab. Becomes a real button when a second tab
/// gives it something to switch from.
fn active_tab(label: &'static str) -> Element<'static, Message> {
    container(text(label).size(13))
        .padding([4, 12])
        .style(|_theme: &Theme| container::Style {
            background: Some(Background::Color(Color::from_rgb(0.25, 0.27, 0.33))),
            border: Border {
                radius: 4.0.into(),
                ..Default::default()
            },
            text_color: Some(Color::from_rgb(0.95, 0.95, 0.97)),
            ..Default::default()
        })
        .into()
}

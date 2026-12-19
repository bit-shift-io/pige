//! Modal dialog cards: a scrim, an elevated card, a title, body and actions.

use iced::widget::{column, container};
use iced::{Element, Fill, Length, Shadow, Vector};

use crate::Message;
use crate::components::styled_text;
use crate::theme::{self, TextRole};

/// A centered modal card over a click-blocking scrim. Screens place this on
/// top of their content with `iced::widget::stack`.
pub fn dialog<'a>(
    title: &str,
    body: Element<'a, Message>,
    actions: Vec<Element<'a, Message>>,
) -> Element<'a, Message> {
    dialog_sized(title, body, actions, theme::active().metrics.dialog_width)
}

/// A dialog with an explicit maximum width. Compose uses this so the message
/// fields get more room than a confirmation card while still sharing the modal
/// scrim, elevation, and action layout.
pub fn dialog_sized<'a>(
    title: &str,
    body: Element<'a, Message>,
    actions: Vec<Element<'a, Message>>,
    max_width: f32,
) -> Element<'a, Message> {
    let palette = theme::active();
    let title_style = palette.role(TextRole::TitleLarge);

    let action_row = crate::components::action_row(actions);

    let card = container(
        column![
            styled_text(title.to_string(), title_style, palette.on_surface),
            body,
            action_row,
        ]
        .spacing(palette.space.lg)
        .width(Fill),
    )
    .width(Fill)
    .max_width(max_width)
    .padding(palette.metrics.dialog_padding)
    .style(move |_| container::Style {
        background: Some(palette.surface_container_high.into()),
        text_color: Some(palette.on_surface),
        border: iced::border::rounded(palette.radius.xl),
        shadow: Shadow {
            color: palette.shadow,
            offset: Vector::new(0.0, palette.metrics.dialog_shadow_y),
            blur_radius: palette.metrics.dialog_shadow_blur,
        },
        ..Default::default()
    });

    container(card)
        .width(Fill)
        .height(Fill)
        .padding(palette.space.xl)
        .center(Length::Fill)
        .style(crate::components::scrim_style())
        .into()
}

/// A dialog listing choices, one text button each, with Cancel. Shows
/// `empty` instead when there is nothing to choose.
pub fn picker_dialog<'a>(
    title: &str,
    items: Vec<(String, Message)>,
    empty: &str,
    on_cancel: Message,
) -> Element<'a, Message> {
    let palette = theme::active();
    let mut list = column![].spacing(palette.space.xs).width(Fill);
    if items.is_empty() {
        list = list.push(styled_text(
            empty.to_string(),
            palette.role(TextRole::BodyMedium),
            palette.on_surface_variant,
        ));
    }
    for (label, message) in items {
        list = list.push(crate::components::button(
            label,
            crate::components::ButtonVariant::Text,
            message,
        ));
    }
    dialog(
        title,
        list.into(),
        vec![crate::components::button(
            "Cancel",
            crate::components::ButtonVariant::Text,
            on_cancel,
        )],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialogs_are_bounded_for_compact_windows() {
        let palette = theme::active();
        assert_eq!(palette.metrics.dialog_width, 480.0);
        assert!(palette.metrics.dialog_padding > 0.0);
    }
}

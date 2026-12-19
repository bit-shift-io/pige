//! Building blocks for settings and form pages: titled section cards, help
//! text, choice chips and action rows. Settings, Advanced, Accounts and
//! Compose share these so every page lines up the same way.

use iced::widget::{Text, column, container, row, space};
use iced::{Alignment, Color, Element, Fill};

use crate::Message;
use crate::components::{card, chip, styled_text};
use crate::theme::{self, TextRole};

/// Text in one of the theme's type roles.
pub fn role_text<'a>(value: impl Into<String>, role: TextRole, color: Color) -> Text<'a> {
    styled_text(value.into(), theme::active().role(role), color)
}

/// The small explanatory line under a control or group.
pub fn supporting_text<'a>(value: impl Into<String>) -> Text<'a> {
    role_text(
        value,
        TextRole::LabelMedium,
        theme::active().on_surface_variant,
    )
}

/// The heading of a group of fields inside a section.
pub fn group_label<'a>(value: impl Into<String>) -> Text<'a> {
    role_text(value, TextRole::LabelLarge, theme::active().on_surface)
}

/// A card holding one titled group of settings or form fields.
pub fn section_card<'a>(
    title: &str,
    body: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    let palette = theme::active();
    card(
        column![
            role_text(title.to_string(), TextRole::TitleSmall, palette.on_surface),
            body.into(),
        ]
        .spacing(palette.space.md)
        .width(Fill),
    )
}

/// A control with its help line beneath, tightly spaced.
pub fn setting<'a>(
    control: impl Into<Element<'a, Message>>,
    help: impl Into<String>,
) -> Element<'a, Message> {
    column![control.into(), supporting_text(help)]
        .spacing(theme::active().space.xs)
        .width(Fill)
        .into()
}

/// A row of single-choice chips, `(label, selected, message)` each. Wraps
/// onto further lines on narrow screens instead of clipping.
pub fn choice_chips<'a>(options: Vec<(&str, bool, Message)>) -> Element<'a, Message> {
    let palette = theme::active();
    let mut chips = row![].spacing(palette.space.sm).align_y(Alignment::Center);
    for (label, selected, message) in options {
        chips = chips.push(chip(label, selected, message));
    }
    chips.wrap().vertical_spacing(palette.space.sm).into()
}

/// An On/Off pair of chips for a boolean setting.
pub fn toggle_chips<'a>(on: bool, message: impl Fn(bool) -> Message) -> Element<'a, Message> {
    choice_chips(vec![
        ("On", on, message(true)),
        ("Off", !on, message(false)),
    ])
}

/// Actions aligned to the end of the row, as in dialogs and form footers.
pub fn action_row<'a>(actions: Vec<Element<'a, Message>>) -> Element<'a, Message> {
    let palette = theme::active();
    let mut actions_row = row![space().width(Fill)]
        .spacing(palette.space.sm)
        .align_y(Alignment::Center)
        .width(Fill);
    for action in actions {
        actions_row = actions_row.push(action);
    }
    actions_row.into()
}

/// A line of status or notice text inset to line up with page content, such
/// as compose's "Sending…" or the reader's signature result.
pub fn inset_line<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    let palette = theme::active();
    container(content)
        .width(Fill)
        .padding([palette.space.xs, palette.space.lg])
        .into()
}

/// A full-width tinted banner carrying a short notice under an app bar
/// ("Account colour updated.", "sign-in was cancelled"). These are
/// confirmations, not errors, so the tint is neutral rather than error-red.
pub fn notice_bar<'a>(message: &str) -> Element<'a, Message> {
    let palette = theme::active();
    container(role_text(
        message.to_string(),
        TextRole::BodyMedium,
        palette.on_secondary_container,
    ))
    .width(Fill)
    .padding([palette.space.sm, palette.space.lg])
    .style(move |_| iced::widget::container::Style {
        background: Some(palette.secondary_container.into()),
        text_color: Some(palette.on_secondary_container),
        ..Default::default()
    })
    .into()
}

/// A centred spinner standing in for content that is still loading.
pub fn loading<'a>(spin_phase: f32) -> Element<'a, Message> {
    container(crate::components::spinner(spin_phase))
        .center_x(Fill)
        .padding(theme::active().space.lg)
        .into()
}

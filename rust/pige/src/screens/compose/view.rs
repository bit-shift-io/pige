//! The compose screen layout, full-pane and docked.

use iced::widget::{column, container};
use iced::{Element, Fill, Length};

use super::*;
use crate::app::App;
use crate::components::{self, ButtonVariant, PaneTone};
use crate::icons;
use crate::message::Message;
use crate::theme::{self, TextRole};

/// The compose surface. Full-screen on compact widths; on wider windows the
/// shell places it in the reader pane slot as a navigation step. Back returns
/// to the pane the composer was opened from, saving a non-empty form first.
pub fn screen<'a>(app: &'a App, compose: &'a ComposeState) -> Element<'a, Message> {
    let palette = theme::active();
    let leading = Some(components::icon_button(
        icons::ARROW_BACK,
        "Back",
        Message::ComposeBack,
    ));

    let page = column![
        components::app_bar(compose.title(), leading, Vec::new()),
        components::scroller(form(
            app,
            compose,
            Length::Fixed(palette.metrics.compose_body_height)
        )),
        action_bar(compose),
    ]
    .spacing(0)
    .width(Fill)
    .height(Fill);

    container(page)
        .width(Fill)
        .height(Fill)
        .style(components::pane_style(PaneTone::Surface))
        .into()
}

/// The composer docked under the reader: a fixed-height surface with a
/// collapse chevron. Collapsed, it is just its app bar.
pub fn docked_screen<'a>(app: &'a App, compose: &'a ComposeState) -> Element<'a, Message> {
    let palette = theme::active();
    let collapse = components::icon_button(
        if app.dock.collapsed {
            icons::EXPAND_LESS
        } else {
            icons::EXPAND_MORE
        },
        if app.dock.collapsed {
            "Restore composer"
        } else {
            "Collapse composer"
        },
        Message::ComposeCollapseToggled,
    );
    if app.dock.collapsed {
        return container(components::app_bar(
            &collapsed_title(compose),
            None,
            vec![collapse],
        ))
        .width(Fill)
        .height(Length::Fixed(palette.metrics.app_bar_height))
        .style(components::pane_style(PaneTone::Surface))
        .into();
    }

    let leading = Some(components::icon_button(
        icons::ARROW_BACK,
        "Back",
        Message::ComposeBack,
    ));
    let page = column![
        components::app_bar(compose.title(), leading, vec![collapse]),
        components::scroller(form(app, compose, Length::Fill)),
        action_bar(compose),
    ]
    .spacing(0)
    .width(Fill)
    .height(Fill);

    container(page)
        .width(Fill)
        .height(Length::Fixed(docked_height(app)))
        .style(components::pane_style(PaneTone::Surface))
        .into()
}

/// The docked composer's pixel height: the collapsed bar, or the user's split
/// of the pane clamped so both the composer and the reader above stay usable.
pub(crate) fn docked_height(app: &App) -> f32 {
    let pane = app.reader_pane_height();
    let floor = crate::app::COMPOSER_MIN_HEIGHT.min(pane.max(1.0));
    (app.dock.split * pane).clamp(floor, (pane - crate::app::READER_MIN_HEIGHT).max(floor))
}

/// The collapsed bar's label: the draft's own subject when there is one — a
/// collapsed reply identified only as "Reply" is less useful than its subject
/// — falling back to the category title while the subject is empty.
pub(crate) fn collapsed_title(compose: &ComposeState) -> String {
    let subject = compose.subject.trim();
    if subject.is_empty() {
        compose.title().to_string()
    } else {
        subject.to_string()
    }
}

pub(crate) fn form<'a>(
    app: &'a App,
    compose: &'a ComposeState,
    body_height: Length,
) -> Element<'a, Message> {
    let palette = theme::active();
    let from = app
        .snapshot
        .accounts
        .iter()
        .find(|account| account.id == compose.account_id)
        .map(|account| account.email.clone());
    let mut fields = column![].spacing(0).width(Fill);
    if let Some(from) = from {
        fields = fields.push(components::compose_line(
            Some("From"),
            components::role_text(from, TextRole::BodyLarge, palette.on_surface).into(),
            None,
        ));
    }
    let show_cc_bcc = compose.shows_cc_bcc();
    for field in [ComposeField::To, ComposeField::Cc, ComposeField::Bcc] {
        if field != ComposeField::To && !show_cc_bcc {
            continue;
        }
        // Gmail's chevron on the To line opens Cc and Bcc.
        let trailing = (field == ComposeField::To && !show_cc_bcc).then(|| {
            components::icon_button(
                icons::EXPAND_MORE,
                "Add Cc and Bcc",
                Message::ComposeShowCcBcc,
            )
        });
        fields = fields.push(components::compose_line(
            Some(field.label()),
            recipient_field_with_suggestions(compose, field),
            trailing,
        ));
        if let Some(panel) = suggestion_panel_for(compose, field) {
            fields = fields.push(panel);
        }
    }
    if let Some(notice) = delivery_notice(&compose.delivery) {
        fields = fields.push(note(components::role_text(
            notice.message,
            TextRole::BodyMedium,
            if notice.warning {
                palette.error
            } else if notice.encrypted {
                palette.primary
            } else {
                palette.on_surface_variant
            },
        )));
    }
    fields = fields
        .push(components::compose_line(
            None,
            components::line_input("Subject", &compose.subject, |value| {
                Message::ComposeField(ComposeField::Subject, value)
            }),
            None,
        ))
        .push(components::text_area(
            "Compose email",
            &compose.body,
            body_height,
            Message::ComposeBody,
        ));

    if !compose.attachments.is_empty() {
        let mut chips = column![].spacing(palette.space.xs).width(Fill);
        for part in &compose.attachments {
            chips = chips.push(components::compose_attachment_chip(
                &part.filename,
                part.bytes.len() as u64,
                compose.previews.get(&part.id).cloned(),
                Message::ComposeRemoveAttachment(part.id.clone()),
            ));
        }
        fields = fields.push(components::inset_line(chips));
    }
    if let Some(warning) = compose.attachment_size_warning() {
        fields = fields.push(note(components::role_text(
            warning,
            TextRole::BodyMedium,
            palette.error,
        )));
    }
    if let Some(notice) = &compose.notice {
        fields = fields.push(note(components::role_text(
            notice.clone(),
            TextRole::BodyMedium,
            palette.error,
        )));
    }
    if compose.busy {
        fields = fields.push(note(components::role_text(
            "Working…",
            TextRole::BodyMedium,
            palette.on_surface_variant,
        )));
    }
    fields.into()
}

/// A status line under the compose lines, inset like their content.
pub(crate) fn note<'a>(text: iced::widget::Text<'a>) -> Element<'a, Message> {
    components::inset_line(text)
}

pub(crate) fn recipient_field_with_suggestions<'a>(
    compose: &'a ComposeState,
    field: ComposeField,
) -> Element<'a, Message> {
    let active = compose
        .recipient_suggestions
        .as_ref()
        .filter(|list| {
            list.key.field == field
                && !list.items.is_empty()
                && compose.is_current_recipient_request(&list.key)
        })
        .map(|list| {
            let selected = list.selected.min(list.items.len() - 1);
            components::SuggestionNavigation {
                previous: Message::RecipientSuggestionMoved {
                    key: list.key.clone(),
                    index: selected.saturating_sub(1),
                },
                next: Message::RecipientSuggestionMoved {
                    key: list.key.clone(),
                    index: (selected + 1).min(list.items.len() - 1),
                },
                // Enter resolves the highlighted row in `update`, so arrows
                // batched with Enter still choose the row the user sees.
                choose: Message::RecipientSuggestionChosen {
                    key: list.key.clone(),
                    index: None,
                },
                dismiss: Message::RecipientSuggestionDismissed(list.key.clone()),
            }
        });

    components::recipient_field(
        "",
        compose.field_value(field),
        move |value| Message::ComposeField(field, value),
        move |caret| Message::ComposeCaret(field, caret),
        active,
    )
}

pub(crate) fn suggestion_panel_for<'a>(
    compose: &'a ComposeState,
    field: ComposeField,
) -> Option<Element<'a, Message>> {
    let list = compose.recipient_suggestions.as_ref().filter(|list| {
        list.key.field == field
            && !list.items.is_empty()
            && compose.is_current_recipient_request(&list.key)
    })?;
    let key = list.key.clone();
    Some(components::suggestion_panel(
        &list.items,
        list.selected,
        &compose.account_id,
        move |index| Message::RecipientSuggestionChosen {
            key: key.clone(),
            index: Some(index),
        },
    ))
}

pub(crate) fn action_bar<'a>(compose: &'a ComposeState) -> Element<'a, Message> {
    let palette = theme::active();
    container(components::action_row(action_buttons(compose)))
        .width(Fill)
        .padding([palette.space.sm, palette.space.lg])
        .into()
}

pub(crate) fn action_buttons<'a>(compose: &'a ComposeState) -> Vec<Element<'a, Message>> {
    if compose.busy {
        return vec![components::button(
            "Cancel",
            ButtonVariant::Text,
            Message::ComposeClose,
        )];
    }
    vec![
        components::icon_button(icons::ATTACH_FILE, "Attach files", Message::ComposeAttach),
        components::button("Discard", ButtonVariant::Danger, Message::ComposeDiscard),
        components::button(
            "Save draft",
            ButtonVariant::Outlined,
            Message::ComposeSaveDraft,
        ),
        components::button_maybe(
            "Send",
            ButtonVariant::Filled,
            compose
                .blocked_delivery()
                .is_none()
                .then_some(Message::ComposeSend),
        ),
    ]
}

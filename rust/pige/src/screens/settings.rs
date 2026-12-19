//! The full-window settings screen: sync interval, notifications, theme, and
//! account management.
//!
//! Like the account screen this is pure layout over [`App`] state. Persisting
//! and rescheduling happen through `Task`/message handling in `update`; nothing
//! here touches SQLite or the network.

use iced::widget::{column, container, row};
use iced::{Alignment, Element, Fill};
use pige_core::settings::{ListStyle, ThemeMode};

use crate::app::{App, LearningConfirm};
use crate::components::{self, ButtonVariant};
use crate::icons;
use crate::message::Message;
use crate::theme::{self, TextRole};

/// The full-window settings screen.
pub fn screen<'a>(app: &'a App) -> Element<'a, Message> {
    let palette = theme::active();
    let leading = Some(components::icon_button(
        icons::ARROW_BACK,
        "Back to mail",
        Message::CloseSettings,
    ));
    let actions = vec![components::button(
        "Save",
        ButtonVariant::Filled,
        Message::SettingsSave,
    )];

    let body = column![
        sync_section(app),
        background_sync_section(app),
        prefetch_section(app),
        notifications_section(app),
        theme_section(app),
        list_style_section(app),
        html_engine_section(app),
        accounts_section(app),
        recipient_suggestions_section(app),
        components::action_card(
            "Advanced",
            "Backup, restore and factory reset.",
            icons::SETTINGS,
            Message::OpenAdvanced,
        ),
    ]
    .spacing(palette.space.lg)
    .width(Fill);

    column![
        components::app_bar("Settings", leading, actions),
        components::scroller(
            container(body)
                .width(Fill)
                .padding([palette.space.lg, palette.space.lg]),
        ),
    ]
    .spacing(0)
    .width(Fill)
    .height(Fill)
    .into()
}

fn sync_section<'a>(app: &'a App) -> Element<'a, Message> {
    let palette = theme::active();
    let body = column![
        components::text_field(
            "Minutes between syncs",
            &app.settings_sync,
            Message::SettingsSyncChanged,
        ),
        styled(
            "1–60 minutes; 0 uses 15. Android schedules at a 15-minute minimum.".to_string(),
            TextRole::LabelMedium,
            palette.on_surface_variant,
        ),
    ]
    .spacing(palette.space.xs)
    .width(Fill);
    section("Sync", body.into())
}

fn background_sync_section<'a>(app: &'a App) -> Element<'a, Message> {
    let palette = theme::active();
    let on = app.settings.background_sync;
    let body = column![
        row![
            components::chip("On", on, Message::SettingsBackgroundSyncToggled(true)),
            components::chip("Off", !on, Message::SettingsBackgroundSyncToggled(false)),
        ]
        .spacing(palette.space.sm)
        .align_y(Alignment::Center),
        styled(
            "Syncs on the interval above while this is on: Android schedules it in the background; the desktop app syncs while it is open.".to_string(),
            TextRole::LabelMedium,
            palette.on_surface_variant,
        ),
    ]
    .spacing(palette.space.xs)
    .width(Fill);
    section("Background sync", body.into())
}

fn prefetch_section<'a>(app: &'a App) -> Element<'a, Message> {
    let palette = theme::active();
    let on = app.settings.prefetch_bodies;
    let body = column![
        row![
            components::chip("On", on, Message::SettingsPrefetchToggled(true)),
            components::chip("Off", !on, Message::SettingsPrefetchToggled(false)),
        ]
        .spacing(palette.space.sm)
        .align_y(Alignment::Center),
        styled(
            "Prefetch Inbox message bodies so mail opens instantly. Turn off on metered or slow connections.".to_string(),
            TextRole::LabelMedium,
            palette.on_surface_variant,
        ),
    ]
    .spacing(palette.space.xs)
    .width(Fill);
    section("Download in advance", body.into())
}

fn notifications_section<'a>(app: &'a App) -> Element<'a, Message> {
    let palette = theme::active();
    let on = app.settings.notifications;
    let body = row![
        components::chip("On", on, Message::SettingsNotificationsToggled(true),),
        components::chip("Off", !on, Message::SettingsNotificationsToggled(false),),
    ]
    .spacing(palette.space.sm)
    .align_y(Alignment::Center);
    section("Notifications", body.into())
}

fn theme_section<'a>(app: &'a App) -> Element<'a, Message> {
    let palette = theme::active();
    let current = app.settings.theme;
    let body = row![
        components::chip(
            "System",
            current == ThemeMode::System,
            Message::SettingsThemeChanged(ThemeMode::System),
        ),
        components::chip(
            "Light",
            current == ThemeMode::Light,
            Message::SettingsThemeChanged(ThemeMode::Light),
        ),
        components::chip(
            "Dark",
            current == ThemeMode::Dark,
            Message::SettingsThemeChanged(ThemeMode::Dark),
        ),
    ]
    .spacing(palette.space.sm)
    .align_y(Alignment::Center);
    section("Theme", body.into())
}

fn html_engine_section<'a>(app: &'a App) -> Element<'a, Message> {
    use pige_core::settings::HtmlEngine;
    let palette = theme::active();
    let current = app.settings.html_engine;
    let mut chips = row![components::chip(
        "Simplified",
        crate::html_render::engine_for(current).is_none(),
        Message::SettingsHtmlEngineChanged(HtmlEngine::Simplified),
    )]
    .spacing(palette.space.sm)
    .align_y(Alignment::Center);
    for engine in pige_render::available() {
        let setting = match engine {
            pige_render::Engine::Blitz => HtmlEngine::Blitz,
            pige_render::Engine::Servo => HtmlEngine::Servo,
        };
        chips = chips.push(components::chip(
            engine.label(),
            current == setting,
            Message::SettingsHtmlEngineChanged(setting),
        ));
    }
    let help = if pige_render::available().is_empty() {
        "This build includes no HTML engine, so mail uses the simplified reader."
    } else {
        "Simplified restyles mail to the app theme. An engine keeps the sender's layout; remote content is never loaded unless you ask."
    };
    let body = column![
        chips,
        styled(help.to_string(), TextRole::LabelMedium, palette.on_surface_variant),
    ]
    .spacing(palette.space.xs)
    .width(Fill);
    section("HTML mail", body.into())
}

fn list_style_section<'a>(app: &'a App) -> Element<'a, Message> {
    let palette = theme::active();
    let current = app.settings.list_style;
    let body = column![
        row![
            components::chip(
                "Plain",
                current == ListStyle::Plain,
                Message::SettingsListStyleChanged(ListStyle::Plain),
            ),
            components::chip(
                "Dividers",
                current == ListStyle::Divider,
                Message::SettingsListStyleChanged(ListStyle::Divider),
            ),
            components::chip(
                "Cards",
                current == ListStyle::Cards,
                Message::SettingsListStyleChanged(ListStyle::Cards),
            ),
        ]
        .spacing(palette.space.sm)
        .align_y(Alignment::Center),
        styled(
            "Choose how messages are separated in every folder: plain rows, a hairline divider, or raised cards like these settings."
                .to_string(),
            TextRole::LabelMedium,
            palette.on_surface_variant,
        ),
    ]
    .spacing(palette.space.xs)
    .width(Fill);
    section("Message list", body.into())
}

fn accounts_section<'a>(app: &'a App) -> Element<'a, Message> {
    let palette = theme::active();
    let mut list = column![].spacing(palette.space.md).width(Fill);

    if app.snapshot.accounts.is_empty() {
        list = list.push(styled(
            "No accounts yet.".to_string(),
            TextRole::BodyMedium,
            palette.on_surface_variant,
        ));
    }

    for account in &app.snapshot.accounts {
        let label = app
            .accounts
            .label_drafts
            .get(&account.id)
            .unwrap_or(&account.label);

        list = list.push(
            column![
                styled(
                    account.email.clone(),
                    TextRole::LabelMedium,
                    palette.on_surface_variant,
                ),
                row![
                    components::text_field("Label", label, {
                        let id = account.id.clone();
                        move |value| Message::AccountLabelDraft(id.clone(), value)
                    }),
                    components::button(
                        "Save",
                        ButtonVariant::Text,
                        Message::AccountLabelCommit(account.id.clone()),
                    ),
                    components::button(
                        "Remove",
                        ButtonVariant::Danger,
                        Message::AccountRemove(account.id.clone()),
                    ),
                ]
                .spacing(palette.space.sm)
                .align_y(Alignment::End)
                .width(Fill),
            ]
            .spacing(palette.space.sm)
            .width(Fill),
        );
    }

    list = list.push(components::button(
        "Add account",
        ButtonVariant::Outlined,
        Message::AddAccount,
    ));

    section("Accounts", list.into())
}

fn recipient_suggestions_section<'a>(app: &'a App) -> Element<'a, Message> {
    let palette = theme::active();
    let mut list = column![].spacing(palette.space.md).width(Fill);

    list = list.push(styled(
        "Learned from synced contacts, accepted sends and mail history. Clearing forgets learned suggestions but keeps synced contacts."
            .to_string(),
        TextRole::LabelMedium,
        palette.on_surface_variant,
    ));

    if app.snapshot.accounts.is_empty() {
        list = list.push(styled(
            "No accounts yet.".to_string(),
            TextRole::BodyMedium,
            palette.on_surface_variant,
        ));
    }

    for account in &app.snapshot.accounts {
        let status = if account.learning_paused {
            "Paused"
        } else {
            "On"
        };
        let mut account_details = column![
            row![
                styled(
                    account.email.clone(),
                    TextRole::LabelMedium,
                    palette.on_surface_variant,
                ),
                styled(
                    format!("Learning {status}"),
                    TextRole::LabelMedium,
                    palette.on_surface,
                ),
            ]
            .spacing(palette.space.sm)
            .align_y(Alignment::Center),
            row![
                components::button(
                    if account.learning_paused {
                        "Resume learning"
                    } else {
                        "Pause learning"
                    },
                    ButtonVariant::Text,
                    Message::LearningPause(account.id.clone(), !account.learning_paused),
                ),
                components::button(
                    "Clear...",
                    ButtonVariant::Danger,
                    Message::LearningClear(account.id.clone()),
                ),
                components::button(
                    "Rebuild...",
                    ButtonVariant::Outlined,
                    Message::LearningRebuild(account.id.clone()),
                ),
            ]
            .spacing(palette.space.sm)
            .align_y(Alignment::Center),
        ]
        .spacing(palette.space.sm)
        .width(Fill);

        // Address-book progress is durable and read locally; it never implies
        // continuous background sync. Contacts remain usable offline.
        for contact in &account.contact_sources {
            let state = if !contact.enabled {
                "off"
            } else if contact.complete {
                "synced"
            } else if contact.scanned > 0 {
                "sync paused"
            } else {
                "not synced yet"
            };
            account_details = account_details.push(styled(
                format!(
                    "Contacts {}: {state} ({} contacts cached)",
                    contact.source, contact.cached
                ),
                TextRole::LabelMedium,
                palette.on_surface_variant,
            ));
        }
        list = list.push(account_details);
    }

    section("Recipient suggestions", list.into())
}

/// Confirmation for the two destructive learning actions. Pause/resume is
/// reversible and needs no dialog. `paused` reflects the account's persistent
/// switch so the rebuild copy never promises a crawl that is not running.
pub(crate) fn learning_confirm_modal(
    confirm: &LearningConfirm,
    paused: bool,
) -> Element<'static, Message> {
    match confirm {
        LearningConfirm::Clear(_) => components::confirm(
            "Clear learned suggestions",
            "This forgets every recipient learned for this account from mail history, accepted sends and compose selections. Synced contacts are kept, and automatic history learning stays off until you rebuild.",
            "Clear",
            true,
            Message::LearningClearConfirmed,
            Message::LearningActionCancelled,
        ),
        LearningConfirm::Rebuild(_) => components::confirm(
            "Rebuild learned suggestions",
            if paused {
                "This discards the account's learned recipients and starts a new full-history learning epoch. Synced contacts are kept. Learning is paused, so resume it before the new crawl runs."
            } else {
                "This discards the account's learned recipients and starts a new full-history learning epoch. Synced contacts are kept; learning continues in the background."
            },
            "Rebuild",
            true,
            Message::LearningRebuildConfirmed,
            Message::LearningActionCancelled,
        ),
    }
}

/// A titled card holding one group of settings.
fn section<'a>(title: &str, body: Element<'a, Message>) -> Element<'a, Message> {
    let palette = theme::active();
    components::card(
        column![
            styled(title.to_string(), TextRole::TitleSmall, palette.on_surface),
            body,
        ]
        .spacing(palette.space.md)
        .width(Fill),
    )
}

fn styled<'a>(
    value: impl Into<String>,
    role: TextRole,
    color: iced::Color,
) -> iced::widget::Text<'a> {
    components::styled_text(value.into(), theme::active().role(role), color)
}

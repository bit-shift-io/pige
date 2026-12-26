//! The full-window settings screen: sync interval, notifications, theme, and
//! account management.
//!
//! Like the account screen this is pure layout over [`App`] state. Persisting
//! and rescheduling happen through `Task`/message handling in `update`; nothing
//! here touches SQLite or the network.

use iced::widget::{column, row};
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
        components::action_card(
            "Accounts",
            "Add, edit, sign in to and remove mail accounts.",
            icons::ACCOUNT_CIRCLE,
            Message::OpenAccounts,
        ),
        sync_section(app),
        background_sync_section(app),
        prefetch_section(app),
        notifications_section(app),
        theme_section(app),
        list_style_section(app),
        collapse_bar_section(app),
        html_engine_section(app),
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

    components::page("Settings", leading, actions, body)
}

fn sync_section<'a>(app: &'a App) -> Element<'a, Message> {
    components::section_card(
        "Sync",
        components::setting(
            components::text_field(
                "Minutes between syncs",
                &app.settings_sync,
                Message::SettingsSyncChanged,
            ),
            "1–60 minutes; 0 uses 15. Android schedules at a 15-minute minimum.",
        ),
    )
}

fn background_sync_section<'a>(app: &'a App) -> Element<'a, Message> {
    components::section_card(
        "Background sync",
        components::setting(
            components::toggle_chips(
                app.settings.background_sync,
                Message::SettingsBackgroundSyncToggled,
            ),
            "Syncs on the interval above while this is on: Android schedules it in the background; the desktop app syncs while it is open.",
        ),
    )
}

fn prefetch_section<'a>(app: &'a App) -> Element<'a, Message> {
    components::section_card(
        "Download in advance",
        components::setting(
            components::toggle_chips(
                app.settings.prefetch_bodies,
                Message::SettingsPrefetchToggled,
            ),
            "Prefetch Inbox message bodies so mail opens instantly. Turn off on metered or slow connections.",
        ),
    )
}

fn notifications_section<'a>(app: &'a App) -> Element<'a, Message> {
    components::section_card(
        "Notifications",
        components::toggle_chips(
            app.settings.notifications,
            Message::SettingsNotificationsToggled,
        ),
    )
}

fn theme_section<'a>(app: &'a App) -> Element<'a, Message> {
    let current = app.settings.theme;
    components::section_card(
        "Theme",
        components::choice_chips(
            [
                ("System", ThemeMode::System),
                ("Light", ThemeMode::Light),
                ("Dark", ThemeMode::Dark),
            ]
            .into_iter()
            .map(|(label, mode)| (label, current == mode, Message::SettingsThemeChanged(mode)))
            .collect(),
        ),
    )
}

fn html_engine_section<'a>(app: &'a App) -> Element<'a, Message> {
    use pige_core::settings::HtmlEngine;
    let current = app.settings.html_engine;
    let mut options = vec![(
        "Simplified",
        crate::html_render::engine_for(current).is_none(),
        Message::SettingsHtmlEngineChanged(HtmlEngine::Simplified),
    )];
    for engine in pige_render::available() {
        let setting = match engine {
            pige_render::Engine::Blitz => HtmlEngine::Blitz,
            pige_render::Engine::Servo => HtmlEngine::Servo,
        };
        options.push((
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
    components::section_card(
        "HTML mail",
        components::setting(components::choice_chips(options), help),
    )
}

fn list_style_section<'a>(app: &'a App) -> Element<'a, Message> {
    let current = app.settings.list_style;
    components::section_card(
        "Message list",
        components::setting(
            components::choice_chips(
                [
                    ("Plain", ListStyle::Plain),
                    ("Dividers", ListStyle::Divider),
                    ("Cards", ListStyle::Cards),
                ]
                .into_iter()
                .map(|(label, style)| {
                    (
                        label,
                        current == style,
                        Message::SettingsListStyleChanged(style),
                    )
                })
                .collect(),
            ),
            "Choose how messages are separated in every folder: plain rows, a hairline divider, or raised cards like these settings.",
        ),
    )
}

fn collapse_bar_section<'a>(app: &'a App) -> Element<'a, Message> {
    components::section_card(
        "Hide top bar while scrolling",
        components::setting(
            components::toggle_chips(
                app.settings.collapse_app_bar,
                Message::SettingsCollapseBarToggled,
            ),
            "The inbox top bar and the message header bar scroll away with the content and slide back as soon as you scroll up. Gives mail more room on a phone.",
        ),
    )
}

fn recipient_suggestions_section<'a>(app: &'a App) -> Element<'a, Message> {
    let palette = theme::active();
    let mut list = column![].spacing(palette.space.md).width(Fill);

    list = list.push(components::supporting_text(
        "Learned from synced contacts, accepted sends and mail history. Clearing forgets learned suggestions but keeps synced contacts.",
    ));

    if app.snapshot.accounts.is_empty() {
        list = list.push(components::role_text(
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
                components::supporting_text(account.email.clone()),
                components::role_text(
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
            account_details = account_details.push(components::supporting_text(format!(
                "Contacts {}: {state} ({} contacts cached)",
                contact.source, contact.cached
            )));
        }
        list = list.push(account_details);
    }

    components::section_card("Recipient suggestions", list)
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

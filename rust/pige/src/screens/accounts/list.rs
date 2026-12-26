//! The account list screen.

use iced::widget::{column, container, row, stack};
use iced::{Alignment, Element, Fill};
use pige_core::account::{ACCOUNT_COLORS, NO_ACCOUNT_COLOR};
use pige_core::api::AccountSummary;

use super::*;
use crate::app::App;
use crate::components::{self, ButtonVariant};
use crate::icons;
use crate::message::Message;
use crate::theme::{self, TextRole};

/// The full-window account screen.
pub fn screen<'a>(app: &'a App) -> Element<'a, Message> {
    let leading = Some(components::icon_button(
        icons::ARROW_BACK,
        "Back",
        Message::CloseAccounts,
    ));
    let actions = if app.accounts.form.is_none() {
        vec![components::icon_button(
            icons::ADD,
            "Add account",
            Message::AccountNew,
        )]
    } else {
        Vec::new()
    };

    let mut page = column![components::app_bar("Accounts", leading, actions)]
        .spacing(0)
        .width(Fill)
        .height(Fill);

    if let Some(notice) = &app.accounts.notice {
        page = page.push(components::notice_bar(notice));
    }

    let body: Element<'a, Message> = if let Some(form) = &app.accounts.form {
        let google_available = app
            .snapshot
            .available_providers
            .iter()
            .any(|provider| provider == pige_core::providers::GMAIL_PROVIDER);
        let proton_available = app
            .snapshot
            .available_providers
            .iter()
            .any(|provider| provider == pige_core::providers::PROTON_PROVIDER);
        components::page_body(form_view(form, google_available, proton_available))
    } else if app.snapshot.accounts.is_empty() {
        // The empty state fills the page, so it sits outside the scroller.
        column![
            components::empty_state(
                "No accounts yet",
                "Add your first mailbox to start syncing mail.",
            ),
            container(add_account_button())
                .padding(theme::active().space.xl)
                .center_x(Fill),
        ]
        .width(Fill)
        .height(Fill)
        .into()
    } else {
        components::page_body(list_view(app))
    };

    page = page.push(body);

    let page: Element<'a, Message> = page.into();

    match &app.accounts.confirm_remove {
        Some(id) => {
            let label = app
                .snapshot
                .accounts
                .iter()
                .find(|account| &account.id == id)
                .map(|account| account.label.clone())
                .unwrap_or_else(|| "this account".to_string());
            let dialog = components::confirm(
                "Remove account",
                &format!(
                    "Remove {label}? Its stored password and cached mail will be deleted. This cannot be undone."
                ),
                "Remove",
                true,
                Message::AccountRemoveConfirmed(id.clone()),
                Message::AccountRemoveCancelled,
            );
            stack![page, dialog].into()
        }
        None => page,
    }
}

pub(crate) fn list_view<'a>(app: &'a App) -> Element<'a, Message> {
    let palette = theme::active();
    let google_available = app
        .snapshot
        .available_providers
        .iter()
        .any(|provider| provider == pige_core::providers::GMAIL_PROVIDER);
    let proton_available = app
        .snapshot
        .available_providers
        .iter()
        .any(|provider| provider == pige_core::providers::PROTON_PROVIDER);

    let mut list = column![].spacing(palette.space.md).width(Fill);
    for account in &app.snapshot.accounts {
        let label = app
            .accounts
            .label_drafts
            .get(&account.id)
            .unwrap_or(&account.label);
        let provider_label = match account.provider.as_str() {
            "gmail" => "Native Google",
            "proton" => "Native Proton Mail",
            "imap-smtp" if looks_like_gmail(&account.email) => "Gmail over IMAP",
            "imap-smtp" => "IMAP/SMTP",
            other => other,
        };

        // The address on its own line so a long one never crowds the
        // buttons; Edit and Remove sit together at the bottom of the card.
        let header = column![
            components::role_text(
                account.email.clone(),
                TextRole::BodyLarge,
                palette.on_surface
            ),
            row![
                components::supporting_text(provider_label),
                components::role_text(
                    account.unavailable_reason.clone().unwrap_or_default(),
                    TextRole::LabelMedium,
                    palette.error
                )
                .width(Fill),
            ]
            .spacing(palette.space.sm)
            .width(Fill),
        ]
        .spacing(palette.space.xs)
        .width(Fill);

        let manage_row = components::action_row(vec![
            components::button(
                "Edit settings",
                ButtonVariant::Outlined,
                Message::AccountEdit(account.id.clone()),
            ),
            components::button(
                "Remove",
                ButtonVariant::Danger,
                Message::AccountRemove(account.id.clone()),
            ),
        ]);

        let label_row = row![
            components::text_field("Label", label, {
                let id = account.id.clone();
                move |value| Message::AccountLabelDraft(id.clone(), value)
            }),
            components::button(
                "Save label",
                ButtonVariant::Text,
                Message::AccountLabelCommit(account.id.clone()),
            ),
        ]
        .spacing(palette.space.sm)
        .align_y(Alignment::End)
        .width(Fill);

        let mut google_actions = row![].spacing(palette.space.sm).align_y(Alignment::Center);
        if account.provider == pige_core::providers::GMAIL_PROVIDER && google_available {
            google_actions = google_actions.push(components::button(
                "Reconnect",
                ButtonVariant::Outlined,
                Message::GoogleAuth {
                    account: Some(account.id.clone()),
                    enable_contacts: false,
                    switch_backend: false,
                },
            ));
            let contacts_on = account.contact_sources.iter().any(|source| {
                source.source.as_str() == pige_core::account::GOOGLE_SAVED_CONTACTS_SOURCE_ID
                    && source.enabled
            });
            google_actions = google_actions.push(components::button(
                if contacts_on {
                    "Disable Google contacts"
                } else {
                    "Enable Google contacts"
                },
                ButtonVariant::Text,
                Message::GoogleContactsToggle(account.id.clone(), !contacts_on),
            ));
        } else if account.provider == pige_core::providers::IMAP_SMTP_PROVIDER
            && google_available
            && looks_like_gmail(&account.email)
        {
            google_actions = google_actions.push(components::button(
                "Switch to native Google",
                ButtonVariant::Outlined,
                Message::GoogleAuth {
                    account: Some(account.id.clone()),
                    enable_contacts: false,
                    switch_backend: true,
                },
            ));
        }
        if account.provider == pige_core::providers::PROTON_PROVIDER && proton_available {
            let contacts_on = account.contact_sources.iter().any(|source| {
                source.source.as_str() == pige_core::account::PROTON_CONTACTS_SOURCE_ID
                    && source.enabled
            });
            google_actions = google_actions.push(components::button(
                "Unlock / reconnect",
                ButtonVariant::Outlined,
                Message::ProtonAuth {
                    account: Some(account.id.clone()),
                    email: account.email.clone(),
                    enable_contacts: contacts_on,
                    resume: true,
                },
            ));
            google_actions = google_actions.push(components::button(
                if contacts_on {
                    "Disable Proton contacts"
                } else {
                    "Enable Proton contacts"
                },
                ButtonVariant::Text,
                Message::ProtonContactsToggle(account.id.clone(), !contacts_on),
            ));
        }

        list = list.push(components::card(
            column![
                header,
                label_row,
                color_picker(account),
                google_actions,
                manage_row,
            ]
            .spacing(palette.space.sm),
        ));
    }
    list = list.push(add_account_button());
    list.into()
}

/// The page's own "Add account" action, below the accounts (the app bar's +
/// does the same).
pub(crate) fn add_account_button<'a>() -> Element<'a, Message> {
    components::button("Add account", ButtonVariant::Outlined, Message::AccountNew)
}

/// Hover names for [`ACCOUNT_COLORS`], in the same order.
pub(crate) const ACCOUNT_COLOR_NAMES: [&str; 8] = [
    "Teal",
    "Indigo",
    "Purple",
    "Pink",
    "Deep orange",
    "Amber",
    "Green",
    "Blue grey",
];

/// A row of palette swatches. The check mark marks the account's current
/// colour; picking another one persists through the API immediately.
pub(crate) fn color_picker<'a>(account: &'a AccountSummary) -> Element<'a, Message> {
    let palette = theme::active();
    let mut swatches = row![].spacing(palette.space.sm).align_y(Alignment::Center);
    swatches = swatches.push(components::swatch(
        None,
        account.color == NO_ACCOUNT_COLOR,
        "No colour",
        Message::SetAccountColor(account.id.clone(), NO_ACCOUNT_COLOR.to_string()),
    ));
    for (hex, name) in ACCOUNT_COLORS.iter().zip(ACCOUNT_COLOR_NAMES) {
        swatches = swatches.push(components::swatch(
            Some(theme::parse_hex_color(hex).unwrap_or(palette.primary)),
            account.color == *hex,
            name,
            Message::SetAccountColor(account.id.clone(), (*hex).to_string()),
        ));
    }

    // Swatches wrap onto a second line on narrow screens instead of clipping.
    row![
        components::supporting_text("Colour"),
        swatches.wrap().vertical_spacing(palette.space.sm),
    ]
    .spacing(palette.space.sm)
    .align_y(Alignment::Center)
    .into()
}

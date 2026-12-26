//! The add/edit account form layout.

use iced::widget::{column, row};
use iced::{Alignment, Element, Fill};
use pige_core::account::{Security, presets::ProviderPreset};

use super::*;
use crate::components::{self, ButtonVariant};
use crate::message::Message;
use crate::theme::{self, TextRole};

pub(crate) fn form_view<'a>(
    form: &'a AccountForm,
    google_available: bool,
    proton_available: bool,
) -> Element<'a, Message> {
    let palette = theme::active();
    let title = if form.native && form.method == AccountMethod::Proton {
        "Proton account"
    } else if form.native {
        "Google account"
    } else if form.editing.is_some() {
        "Edit account"
    } else {
        "Add account"
    };
    let is_google = form.method == AccountMethod::Google;
    let is_proton = form.method == AccountMethod::Proton;

    let mut fields = column![components::role_text(
        title,
        TextRole::TitleMedium,
        palette.on_surface
    )]
    .spacing(palette.space.md)
    .width(Fill);

    if !form.native && form.editing.is_none() {
        let mut methods = row![].spacing(palette.space.sm).align_y(Alignment::Center);
        if google_available {
            methods = methods.push(components::chip(
                "Google account",
                is_google,
                Message::AccountMethodChanged(AccountMethod::Google),
            ));
        } else {
            methods = methods.push(components::supporting_text(
                "Google account (not available in this build)",
            ));
        }
        if proton_available {
            methods = methods.push(components::chip(
                "Proton account",
                is_proton,
                Message::AccountMethodChanged(AccountMethod::Proton),
            ));
        } else {
            methods = methods.push(components::supporting_text(
                "Proton account (not available in this build)",
            ));
        }
        methods = methods.push(components::chip(
            "IMAP/SMTP",
            !is_google && !is_proton,
            Message::AccountMethodChanged(AccountMethod::Imap),
        ));
        fields = fields
            .push(components::group_label("Account type"))
            .push(methods.wrap().vertical_spacing(palette.space.sm));
    }

    if is_google {
        fields = fields.push(components::role_text(if form.native {
                "Reconnect this account with Google. No password is stored, and existing local mail stays cached."
            } else {
                "Sign in with Google in your browser. Pige stores no password and uses Gmail's native API instead of IMAP."
            }, TextRole::BodyMedium, palette.on_surface_variant));
        if form.editing.is_some() {
            fields = fields.push(components::role_text(
                format!("{} — {}", form.label, form.email),
                TextRole::LabelMedium,
                palette.on_surface,
            ));
        }
        if google_available {
            fields = fields.push(components::chip(
                "Sync Google contacts (optional)",
                form.google_contacts,
                Message::AccountGoogleContactsToggled(!form.google_contacts),
            ));
        }
        if !form.native {
            fields = fields
                .push(components::text_field("Label", &form.label, |value| {
                    Message::AccountFieldChanged(AccountField::Label, value)
                }))
                .push(components::text_field(
                    "Display name",
                    &form.display_name,
                    |value| Message::AccountFieldChanged(AccountField::DisplayName, value),
                ));
        }
    } else if is_proton {
        fields = fields.push(components::role_text(
            proton_setup_copy(),
            TextRole::BodyMedium,
            palette.on_surface_variant,
        ));
        fields = fields
            .push(components::text_field("Email", &form.email, |value| {
                Message::AccountFieldChanged(AccountField::Email, value)
            }))
            .push(components::text_field("Label", &form.label, |value| {
                Message::AccountFieldChanged(AccountField::Label, value)
            }))
            .push(components::text_field(
                "Display name",
                &form.display_name,
                |value| Message::AccountFieldChanged(AccountField::DisplayName, value),
            ))
            .push(components::chip(
                "Sync Proton contacts (read-only, optional)",
                form.proton_contacts,
                Message::ProtonContactsToggled(!form.proton_contacts),
            ));
        if let TestState::Failed(error) = &form.test {
            fields = fields.push(components::role_text(
                error.clone(),
                TextRole::BodyMedium,
                palette.error,
            ));
        }
        if let Some(prompt) = form.proton_prompt() {
            fields = fields.push(components::role_text(
                prompt,
                TextRole::BodyMedium,
                palette.on_surface,
            ));
            if form.proton_accepts_answer() {
                fields = fields.push(components::password_field(
                    "Proton answer",
                    &form.proton_answer,
                    form.show_password,
                    Message::TogglePasswordVisible,
                    |value| Message::ProtonAnswerChanged(crate::message::Password::new(value)),
                ));
            }
            if let Some(url) = form.proton_verification_url() {
                fields = fields.push(components::button(
                    "Open verification page",
                    ButtonVariant::Outlined,
                    Message::OpenUrl(url.to_string()),
                ));
            }
        }
    } else {
        let mut providers = row![].spacing(palette.space.sm).align_y(Alignment::Center);
        for choice in ProviderPreset::CHOICES {
            providers = providers.push(components::chip(
                choice.label(),
                form.preset == choice,
                Message::AccountPresetChanged(choice),
            ));
        }
        fields = fields
            .push(components::text_field("Label", &form.label, |value| {
                Message::AccountFieldChanged(AccountField::Label, value)
            }))
            .push(components::text_field("Email", &form.email, |value| {
                Message::AccountFieldChanged(AccountField::Email, value)
            }))
            .push(components::text_field(
                "Display name",
                &form.display_name,
                |value| Message::AccountFieldChanged(AccountField::DisplayName, value),
            ))
            .push(components::text_field(
                "Username",
                &form.username,
                |value| Message::AccountFieldChanged(AccountField::Username, value),
            ))
            .push(components::password_field(
                "Password",
                &form.password,
                form.show_password,
                Message::TogglePasswordVisible,
                |value| Message::AccountPasswordChanged(crate::message::Password::new(value)),
            ))
            .push(components::supporting_text(if form.editing.is_some() {
                "Re-enter the password to test and save this account."
            } else {
                "Use an app password where your provider requires one."
            }))
            .push(components::group_label("IMAP provider"))
            .push(providers.wrap().vertical_spacing(palette.space.sm))
            .push(components::supporting_text(form.preset.hint()))
            .push(components::group_label("IMAP"))
            .push(components::text_field("Host", &form.imap_host, |value| {
                Message::AccountFieldChanged(AccountField::ImapHost, value)
            }))
            .push(components::text_field("Port", &form.imap_port, |value| {
                Message::AccountFieldChanged(AccountField::ImapPort, value)
            }))
            .push(security_row(
                "IMAP security",
                form.imap_security,
                Message::AccountImapSecurityChanged(Security::Tls),
                Message::AccountImapSecurityChanged(Security::StartTls),
            ))
            .push(components::group_label("SMTP"))
            .push(components::text_field("Host", &form.smtp_host, |value| {
                Message::AccountFieldChanged(AccountField::SmtpHost, value)
            }))
            .push(components::text_field("Port", &form.smtp_port, |value| {
                Message::AccountFieldChanged(AccountField::SmtpPort, value)
            }))
            .push(security_row(
                "SMTP security",
                form.smtp_security,
                Message::AccountSmtpSecurityChanged(Security::Tls),
                Message::AccountSmtpSecurityChanged(Security::StartTls),
            ));

        match &form.test {
            TestState::Idle => {}
            TestState::Testing => {
                fields = fields.push(components::role_text(
                    "Testing connection…",
                    TextRole::BodyMedium,
                    palette.on_surface_variant,
                ));
            }
            TestState::Passed => {
                fields = fields.push(components::role_text(
                    "Connection works.",
                    TextRole::BodyMedium,
                    palette.primary,
                ));
            }
            TestState::Failed(error) => {
                fields = fields.push(components::role_text(
                    error.clone(),
                    TextRole::BodyMedium,
                    palette.error,
                ));
            }
        }
    }

    let actions = if form.busy {
        row![components::role_text(
            "Working…",
            TextRole::BodyMedium,
            palette.on_surface_variant
        )]
    } else if is_google {
        let mut actions = row![components::button(
            "Cancel",
            ButtonVariant::Text,
            Message::AccountCancel
        )]
        .spacing(palette.space.sm)
        .align_y(Alignment::Center);
        if google_available {
            actions = actions.push(components::button(
                if form.editing.is_some() {
                    "Reconnect with Google"
                } else {
                    "Sign in with Google"
                },
                ButtonVariant::Filled,
                Message::GoogleAuth {
                    account: form.editing.clone(),
                    enable_contacts: form.google_contacts,
                    // A native account reconnects in place. If this ever renders
                    // for an IMAP edit, it must take the explicit, pre-flighted
                    // switch path rather than silently converting the backend.
                    switch_backend: form.editing.is_some() && !form.native,
                },
            ));
        }
        actions
    } else if is_proton {
        let mut actions = row![components::button(
            "Cancel",
            ButtonVariant::Text,
            Message::AccountCancel
        )]
        .spacing(palette.space.sm)
        .align_y(Alignment::Center);
        if proton_available {
            if form.proton_challenge.is_some() {
                if form.proton_accepts_answer() {
                    actions = actions.push(components::button(
                        "Continue",
                        ButtonVariant::Filled,
                        Message::ProtonAuthSubmit,
                    ));
                }
            } else {
                actions = actions.push(components::button(
                    if form.editing.is_some() {
                        "Unlock / reconnect with Proton"
                    } else {
                        "Sign in with Proton"
                    },
                    ButtonVariant::Filled,
                    Message::ProtonAuth {
                        account: form.editing.clone(),
                        email: form.email.clone(),
                        enable_contacts: form.proton_contacts,
                        resume: form.editing.is_some(),
                    },
                ));
            }
        } else {
            actions = actions.push(components::supporting_text(
                "Native Proton is not available in this build.",
            ));
        }
        actions
    } else {
        let mut actions = row![
            components::button(
                "Test connection",
                ButtonVariant::Outlined,
                Message::AccountTest,
            ),
            components::button("Cancel", ButtonVariant::Text, Message::AccountCancel),
            components::button(
                if form.editing.is_some() {
                    "Save changes"
                } else {
                    "Save account"
                },
                ButtonVariant::Filled,
                Message::AccountSave,
            ),
        ]
        .spacing(palette.space.sm)
        .align_y(Alignment::Center);
        if form.editing.is_some() && google_available && looks_like_gmail(&form.email) {
            actions = actions.push(components::button(
                "Switch to native Google",
                ButtonVariant::Outlined,
                Message::GoogleAuth {
                    account: form.editing.clone(),
                    enable_contacts: form.google_contacts,
                    switch_backend: true,
                },
            ));
        }
        actions
    };

    column![fields, actions]
        .spacing(palette.space.lg)
        .width(Fill)
        .max_width(palette.metrics.dialog_width)
        .into()
}

/// Setup copy for the native Proton pane. It deliberately promises only the
/// supported interactive flow and never IMAP, SMTP, OAuth or an app-password
/// shortcut.
pub fn proton_setup_copy() -> &'static str {
    "Sign in directly with your Proton account email and password. Pige asks for \
     two-step verification, the mailbox password and human verification only when \
     Proton requires them. Mail is end-to-end encrypted where Proton provides keys; \
     ordinary external recipients are labelled clearly before sending."
}

pub(crate) fn looks_like_gmail(email: &str) -> bool {
    let domain = email.rsplit('@').next().unwrap_or_default().to_lowercase();
    domain == "gmail.com" || domain == "googlemail.com"
}

pub(crate) fn security_row<'a>(
    label: &str,
    current: Security,
    tls: Message,
    starttls: Message,
) -> Element<'a, Message> {
    let palette = theme::active();
    row![
        components::supporting_text(label),
        components::chip("TLS", current == Security::Tls, tls),
        components::chip("STARTTLS", current == Security::StartTls, starttls),
    ]
    .spacing(palette.space.sm)
    .align_y(Alignment::Center)
    .into()
}

use super::*;
use crate::message::AccountSaveResult;
use pige_core::account::{Account, AccountId, Security, presets::ProviderPreset};
use pige_core::api::{AccountSummary, ModelSnapshot};

#[test]
fn proton_setup_has_no_imap_or_oauth_promise() {
    let form = AccountForm::proton("alice@proton.me".to_string());
    assert_eq!(form.method, AccountMethod::Proton);
    assert_eq!(form.email, "alice@proton.me");
    assert!(
        form.imap_host.is_empty() && form.smtp_host.is_empty(),
        "Proton setup must not invent IMAP/SMTP endpoints"
    );
    assert!(
        form.password.is_empty(),
        "the Proton password is requested by the interactive challenge, never the IMAP form field"
    );
    let copy = proton_setup_copy().to_ascii_lowercase();
    for forbidden in ["imap", "smtp", "oauth", "app password"] {
        assert!(
            !copy.contains(forbidden),
            "Proton setup copy must not promise {forbidden}: {copy}"
        );
    }
    assert!(
        copy.contains("password") && copy.contains("two-step"),
        "Proton setup copy explains the interactive sign-in: {copy}"
    );
}

#[test]
fn a_new_form_starts_with_gmail_defaults() {
    let form = AccountForm::new();
    assert_eq!(form.preset, ProviderPreset::Gmail);
    assert_eq!(form.imap_host, "imap.gmail.com");
    assert_eq!(form.smtp_port, "465");
    assert_eq!(form.label, "Personal");
    assert_eq!(form.test, TestState::Idle);
}

#[test]
fn google_onboarding_is_separate_from_the_gmail_imap_preset() {
    let mut form = AccountForm::new();
    form.choose_method(AccountMethod::Google);
    assert_eq!(form.method, AccountMethod::Google);
    // The Gmail preset is still IMAP; selecting Google never invents a
    // password requirement or reuses the IMAP server fields.
    form.choose_preset(ProviderPreset::Gmail);
    assert_eq!(form.method, AccountMethod::Google);
    assert_eq!(form.imap_host, "imap.gmail.com");
}

#[test]
fn an_existing_gmail_imap_account_still_edits_as_imap() {
    let account = Account {
        id: AccountId("imap-gmail".into()),
        label: "Old Gmail".into(),
        email: "person@gmail.com".into(),
        display_name: "Person".into(),
        backend: pige_core::account::MailBackend::ImapSmtp {
            username: "person@gmail.com".into(),
            imap: pige_core::account::ServerConfig {
                host: "imap.gmail.com".into(),
                port: 993,
                security: Security::Tls,
            },
            smtp: pige_core::account::ServerConfig {
                host: "smtp.gmail.com".into(),
                port: 465,
                security: Security::Tls,
            },
            auth: pige_core::account::AuthKind::Password,
        },
        contact_sources: Vec::new(),
        sort_order: 0,
        color: None,
    };
    let form = AccountForm::from_account(&account);
    assert_eq!(form.method, AccountMethod::Imap);
    assert!(!form.native);
    assert_eq!(form.imap_host, "imap.gmail.com");
    assert_eq!(form.smtp_host, "smtp.gmail.com");
    assert!(looks_like_gmail(&form.email));
}

#[test]
fn a_native_google_account_cannot_be_saved_as_imap() {
    let account = Account {
        id: AccountId("native".into()),
        label: "Google".into(),
        email: "person@example.com".into(),
        display_name: "Person".into(),
        backend: pige_core::account::MailBackend::gmail("google-user"),
        contact_sources: Vec::new(),
        sort_order: 0,
        color: None,
    };
    let mut form = AccountForm::from_account(&account);
    assert_eq!(form.method, AccountMethod::Google);
    assert!(form.native);
    form.choose_method(AccountMethod::Imap);
    assert_eq!(
        form.method,
        AccountMethod::Google,
        "a native account has no IMAP endpoints to edit"
    );
}

#[test]
fn disabled_google_contacts_stay_off_across_edit_and_reconnect() {
    let mut account = Account {
        id: AccountId("native".into()),
        label: "Google".into(),
        email: "person@example.com".into(),
        display_name: "Person".into(),
        backend: pige_core::account::MailBackend::gmail("google-user"),
        contact_sources: pige_core::account::google_contact_sources(),
        sort_order: 0,
        color: None,
    };
    for source in &mut account.contact_sources {
        source.enabled = false;
    }

    let form = AccountForm::from_account(&account);
    assert!(form.native);
    assert_eq!(form.method, AccountMethod::Google);
    assert!(
        !form.google_contacts,
        "a disabled Google contact source must not become an opt-in when the edit form reconnects"
    );
}

#[test]
fn an_imap_edit_cannot_choose_google_without_the_gated_switch() {
    let account = Account {
        id: AccountId("imap-gmail".into()),
        label: "Old Gmail".into(),
        email: "person@gmail.com".into(),
        display_name: "Person".into(),
        backend: pige_core::account::MailBackend::ImapSmtp {
            username: "person@gmail.com".into(),
            imap: pige_core::account::ServerConfig {
                host: "imap.gmail.com".into(),
                port: 993,
                security: Security::Tls,
            },
            smtp: pige_core::account::ServerConfig {
                host: "smtp.gmail.com".into(),
                port: 465,
                security: Security::Tls,
            },
            auth: pige_core::account::AuthKind::Password,
        },
        contact_sources: Vec::new(),
        sort_order: 0,
        color: None,
    };
    let mut form = AccountForm::from_account(&account);
    form.choose_method(AccountMethod::Google);
    assert_eq!(
        form.method,
        AccountMethod::Imap,
        "an IMAP edit must use the explicit switch action, not a silent Google reconnect"
    );
}

#[test]
fn choosing_a_preset_fills_both_servers_and_security() {
    let mut form = AccountForm::new();
    form.choose_preset(ProviderPreset::Fastmail);
    assert_eq!(form.imap_host, "imap.fastmail.com");
    assert_eq!(form.smtp_host, "smtp.fastmail.com");
    assert_eq!(form.imap_security, Security::Tls);

    form.choose_preset(ProviderPreset::Manual);
    assert!(form.imap_host.is_empty());
    assert!(form.imap_port.is_empty());
    assert!(form.smtp_host.is_empty());
}

#[test]
fn editing_an_account_preserves_identity_and_never_reads_a_password_back() {
    let account = Account {
        id: AccountId("account-1".into()),
        label: "Work".into(),
        email: "grace@example.com".into(),
        display_name: "Grace".into(),
        backend: pige_core::account::MailBackend::ImapSmtp {
            username: "grace@example.com".into(),
            imap: pige_core::account::ServerConfig {
                host: "imap.fastmail.com".into(),
                port: 993,
                security: Security::Tls,
            },
            smtp: pige_core::account::ServerConfig {
                host: "smtp.fastmail.com".into(),
                port: 465,
                security: Security::Tls,
            },
            auth: pige_core::account::AuthKind::Password,
        },
        contact_sources: Vec::new(),
        sort_order: 0,
        color: None,
    };

    let form = AccountForm::from_account(&account);
    assert_eq!(form.editing, Some(AccountId("account-1".into())));
    assert_eq!(form.preset, ProviderPreset::Fastmail);
    assert!(form.password.is_empty());
}

#[test]
fn form_ports_parse_and_bad_ports_fail_before_any_network_call() {
    let mut form = AccountForm::new();
    form.email = "ada@example.com".to_string();
    form.username = "ada@example.com".to_string();
    form.password = "secret".to_string();
    let input = form.to_input().expect("valid form");
    assert_eq!(input.imap.port, 993);

    form.imap_port = "nope".to_string();
    let error = form.to_input().expect_err("bad port");
    assert!(error.contains("IMAP port"));

    form.imap_port = "0".to_string();
    assert!(form.to_input().is_err());
}

#[test]
fn an_empty_username_defaults_to_the_email() {
    let mut form = AccountForm::new();
    form.email = "ada@example.com".to_string();
    form.password = "secret".to_string();
    let input = form.to_input().expect("valid form");
    assert_eq!(input.username, "ada@example.com");
}

#[test]
fn save_result_keeps_the_snapshot_and_optional_session_warning() {
    let result = AccountSaveResult {
        snapshot: ModelSnapshot::default(),
        warning: Some("session only".to_string()),
        account_id: AccountId("acc".into()),
    };
    assert!(result.warning.as_deref() == Some("session only"));
}

#[test]
fn list_row_proton_reconnect_opens_the_challenge_pane() {
    let mut state = AccountsState::default();
    let summary = AccountSummary {
        id: AccountId("proton-1".into()),
        label: "Proton".into(),
        email: "alice@proton.me".into(),
        unread: 0,
        color: "#00897b".into(),
        learning_paused: false,
        contact_sources: Vec::new(),
        provider: pige_core::providers::PROTON_PROVIDER.into(),
        available: true,
        unavailable_reason: None,
    };

    state.start_proton_reconnect(&summary);

    let form = state.form.as_ref().expect("a Proton form is open");
    assert_eq!(form.method, AccountMethod::Proton);
    assert_eq!(form.editing, Some(summary.id.clone()));
    assert_eq!(form.email, "alice@proton.me");
    assert!(form.busy, "the reconnect starts immediately");
    assert_eq!(
        form.proton_prompt(),
        None,
        "no prompt exists until the provider returns a challenge"
    );
}

#[test]
fn state_open_populates_label_drafts() {
    let snapshot = ModelSnapshot {
        accounts: vec![pige_core::api::AccountSummary {
            id: AccountId("a".into()),
            label: "Personal".into(),
            email: "ada@example.com".into(),
            unread: 0,
            color: "#00897b".into(),
            learning_paused: false,
            contact_sources: Vec::new(),
            provider: "imap-smtp".into(),
            available: true,
            unavailable_reason: None,
        }],
        ..ModelSnapshot::default()
    };
    let mut state = AccountsState::default();
    state.open(&snapshot);
    assert_eq!(
        state
            .label_drafts
            .get(&AccountId("a".into()))
            .map(String::as_str),
        Some("Personal")
    );
}

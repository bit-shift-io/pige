//! The add/edit account form model and its validation.

use pige_core::account::{
    Account, AccountId, Security,
    presets::{ProviderPreset, detect, preset},
};
use pige_core::api::AccountInput;

/// Which form field changed. Keeping the changes in one enum avoids a message
/// variant per field while still letting `update` know whether to re-derive the
/// username or reset the provider choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountField {
    Label,
    Email,
    DisplayName,
    Username,
    Password,
    ImapHost,
    ImapPort,
    SmtpHost,
    SmtpPort,
}

/// How a new account authenticates. Native Google is deliberately separate from
/// the existing Gmail-over-IMAP preset: an existing Gmail IMAP account keeps
/// editing its servers until the user explicitly switches it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountMethod {
    Google,
    Proton,
    Imap,
}

/// The result of the last connection test.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TestState {
    #[default]
    Idle,
    Testing,
    Passed,
    Failed(String),
}

/// Form data for adding or editing one account.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountForm {
    pub editing: Option<AccountId>,
    pub method: AccountMethod,
    /// True when editing an account that has no IMAP endpoints (native Gmail).
    /// Such an account can only reconnect through Google sign-in.
    pub native: bool,
    /// The user's optional Google People opt-in for a new or re-authenticated
    /// Google account.
    pub google_contacts: bool,
    /// The user's Proton contact-sync opt-in. Proton contacts are read-only and
    /// part of the account session, so no separate OAuth grant is involved.
    pub proton_contacts: bool,
    pub label: String,
    pub email: String,
    pub display_name: String,
    pub username: String,
    pub password: String,
    pub preset: ProviderPreset,
    pub imap_host: String,
    pub imap_port: String,
    pub imap_security: Security,
    pub smtp_host: String,
    pub smtp_port: String,
    pub smtp_security: Security,
    pub test: TestState,
    pub busy: bool,
    /// The live Proton challenge, if the interactive adapter is waiting for an
    /// answer. Only provider-owned prompts are stored; raw wire JSON never is.
    pub proton_attempt: Option<pige_core::providers::AuthAttemptId>,
    pub proton_challenge: Option<pige_core::auth::AuthChallenge>,
    /// Redacted password/code/token input for the current Proton challenge.
    pub proton_answer: String,
    /// Whether password fields show their text instead of masking it. Per
    /// form, so it is off again for every new or reopened form.
    pub show_password: bool,
}

impl std::fmt::Debug for AccountForm {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AccountForm")
            .field("editing", &self.editing)
            .field("method", &self.method)
            .field("native", &self.native)
            .field("google_contacts", &self.google_contacts)
            .field("proton_contacts", &self.proton_contacts)
            .field("label", &self.label)
            .field("email", &self.email)
            .field("display_name", &self.display_name)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("preset", &self.preset)
            .field("imap_host", &self.imap_host)
            .field("imap_port", &self.imap_port)
            .field("imap_security", &self.imap_security)
            .field("smtp_host", &self.smtp_host)
            .field("smtp_port", &self.smtp_port)
            .field("smtp_security", &self.smtp_security)
            .field("test", &self.test)
            .field("busy", &self.busy)
            .field("proton_attempt", &self.proton_attempt)
            .field("proton_challenge", &self.proton_challenge)
            .field("proton_answer", &"<redacted>")
            .finish()
    }
}

impl AccountForm {
    /// A new account starts on the primary v1 provider, Gmail, with a friendly
    /// default label the user can overwrite.
    pub fn new() -> Self {
        let defaults = preset(ProviderPreset::Gmail);
        Self {
            editing: None,
            method: AccountMethod::Imap,
            native: false,
            google_contacts: false,
            proton_contacts: false,
            label: "Personal".to_string(),
            email: String::new(),
            display_name: String::new(),
            username: String::new(),
            password: String::new(),
            preset: ProviderPreset::Gmail,
            imap_host: defaults.imap_host.to_string(),
            imap_port: defaults.imap_port.to_string(),
            imap_security: defaults.security,
            smtp_host: defaults.smtp_host.to_string(),
            smtp_port: defaults.smtp_port.to_string(),
            smtp_security: defaults.security,
            test: TestState::Idle,
            busy: false,
            proton_attempt: None,
            proton_challenge: None,
            proton_answer: String::new(),
            show_password: false,
        }
    }

    /// Start the native Proton setup pane. Proton has no IMAP/SMTP endpoints
    /// and no OAuth browser redirect: the interactive adapter asks for the
    /// account password, two-step code, mailbox password and human
    /// verification only when the server requires each one.
    pub fn proton(email: String) -> Self {
        let mut form = Self::new();
        form.method = AccountMethod::Proton;
        form.email = email;
        form.proton_contacts = false;
        // Proton has no IMAP/SMTP endpoints; never leave the Gmail preset
        // values looking like a promised configuration.
        form.imap_host.clear();
        form.imap_port.clear();
        form.smtp_host.clear();
        form.smtp_port.clear();
        form.preset = ProviderPreset::Manual;
        form
    }

    /// Edit an existing account. The password is never read back from the
    /// keychain; the user re-enters it to test and save.
    ///
    /// The form edits IMAP/SMTP accounts only. A native account (Gmail or
    /// Proton) has no endpoints, so the form is left with empty, manual fields
    /// rather than inventing a server for it; the API also refuses to convert a
    /// native backend through this form.
    pub fn from_account(account: &Account) -> Self {
        let imap_smtp = account.imap_smtp();
        let (username, imap_host, imap_port, imap_security, smtp_host, smtp_port, smtp_security) =
            match imap_smtp {
                Some((username, imap, smtp, _auth)) => (
                    username.to_string(),
                    imap.host.clone(),
                    imap.port.to_string(),
                    imap.security,
                    smtp.host.clone(),
                    smtp.port.to_string(),
                    smtp.security,
                ),
                None => (
                    String::new(),
                    String::new(),
                    String::new(),
                    Security::Tls,
                    String::new(),
                    String::new(),
                    Security::Tls,
                ),
            };
        let preset = match imap_smtp {
            Some(_) => detect(&imap_host, &smtp_host),
            None => ProviderPreset::Manual,
        };
        let native = imap_smtp.is_none();
        let proton = matches!(
            account.backend,
            pige_core::account::MailBackend::Proton { .. }
        );
        let google_contacts = account.contact_sources.iter().any(|source| {
            source.id.as_str() == pige_core::account::GOOGLE_SAVED_CONTACTS_SOURCE_ID
                && source.enabled
        });
        let proton_contacts = account.contact_sources.iter().any(|source| {
            source.id.as_str() == pige_core::account::PROTON_CONTACTS_SOURCE_ID && source.enabled
        });
        Self {
            editing: Some(account.id.clone()),
            method: if proton {
                AccountMethod::Proton
            } else if native {
                AccountMethod::Google
            } else {
                AccountMethod::Imap
            },
            native,
            google_contacts,
            proton_contacts,
            label: account.label.clone(),
            email: account.email.clone(),
            display_name: account.display_name.clone(),
            username,
            password: String::new(),
            preset,
            imap_host,
            imap_port,
            imap_security,
            smtp_host,
            smtp_port,
            smtp_security,
            test: TestState::Idle,
            busy: false,
            proton_attempt: None,
            proton_challenge: None,
            proton_answer: String::new(),
            show_password: false,
        }
    }

    pub fn apply_field(&mut self, field: AccountField, value: String) {
        match field {
            AccountField::Label => self.label = value,
            AccountField::Email => self.email = value,
            AccountField::DisplayName => self.display_name = value,
            AccountField::Username => self.username = value,
            AccountField::Password => self.password = value,
            AccountField::ImapHost => {
                self.imap_host = value;
                self.preset = detect(&self.imap_host, &self.smtp_host);
            }
            AccountField::ImapPort => self.imap_port = value,
            AccountField::SmtpHost => {
                self.smtp_host = value;
                self.preset = detect(&self.imap_host, &self.smtp_host);
            }
            AccountField::SmtpPort => self.smtp_port = value,
        }
        self.test = TestState::Idle;
    }

    /// Record a live Proton challenge and clear the previous secret answer.
    pub fn set_proton_challenge(
        &mut self,
        attempt: pige_core::providers::AuthAttemptId,
        challenge: pige_core::auth::AuthChallenge,
    ) {
        self.proton_attempt = Some(attempt);
        self.proton_challenge = Some(challenge);
        self.proton_answer.clear();
        self.busy = false;
    }

    /// Drop every in-flight Proton challenge (completed, cancelled, or closed).
    pub fn clear_proton_challenge(&mut self) {
        self.proton_attempt = None;
        self.proton_challenge = None;
        self.proton_answer.clear();
    }

    /// A user-facing prompt for the current Proton challenge. No raw server
    /// challenge payload is rendered.
    pub fn proton_prompt(&self) -> Option<String> {
        use pige_core::auth::AuthChallenge;
        match self.proton_challenge.as_ref()? {
            AuthChallenge::Password { username } => Some(match username {
                Some(username) if !username.trim().is_empty() => {
                    format!("Enter the Proton account password for {username}.")
                }
                _ => "Enter your Proton account password.".to_string(),
            }),
            AuthChallenge::Totp => {
                Some("Enter the six-digit two-step code from your authenticator.".to_string())
            }
            AuthChallenge::MailboxPassword => Some(
                "Enter your Proton mailbox password to unlock this account's keys.".to_string(),
            ),
            AuthChallenge::HumanVerification(challenge) => {
                Some(if challenge.instructions.is_empty() {
                    "Complete Proton's human verification, then paste the verification token."
                        .to_string()
                } else if challenge.instructions.starts_with("https://") {
                    "Complete Proton's human verification at the page below, then paste the verification token."
                        .to_string()
                } else {
                    challenge.instructions.clone()
                })
            }
            AuthChallenge::Unsupported { reason } => Some(reason.clone()),
            AuthChallenge::Browser(_) => Some(
                "This sign-in step is not supported by the Proton adapter in this build."
                    .to_string(),
            ),
        }
    }

    /// Whether the current challenge accepts a typed secret/token.
    pub fn proton_accepts_answer(&self) -> bool {
        use pige_core::auth::AuthChallenge;
        matches!(
            self.proton_challenge,
            Some(
                AuthChallenge::Password { .. }
                    | AuthChallenge::Totp
                    | AuthChallenge::MailboxPassword
                    | AuthChallenge::HumanVerification(_)
            )
        )
    }

    /// The verification page opened by the human-verification prompt, when the
    /// provider supplied one.
    pub fn proton_verification_url(&self) -> Option<&str> {
        match self.proton_challenge.as_ref()? {
            pige_core::auth::AuthChallenge::HumanVerification(challenge)
                if challenge.instructions.starts_with("https://") =>
            {
                Some(challenge.instructions.as_str())
            }
            _ => None,
        }
    }

    /// Fill the server fields from a provider preset. Manual clears them so the
    /// form never claims an endpoint the user has not supplied.
    pub fn choose_preset(&mut self, name: ProviderPreset) {
        self.preset = name;
        let defaults = preset(name);
        if name == ProviderPreset::Manual {
            self.imap_host.clear();
            self.imap_port.clear();
            self.smtp_host.clear();
            self.smtp_port.clear();
        } else {
            self.imap_host = defaults.imap_host.to_string();
            self.imap_port = defaults.imap_port.to_string();
            self.smtp_host = defaults.smtp_host.to_string();
            self.smtp_port = defaults.smtp_port.to_string();
        }
        self.imap_security = defaults.security;
        self.smtp_security = defaults.security;
        self.test = TestState::Idle;
    }

    /// Select the native Google or manual IMAP/SMTP path. Switching to IMAP
    /// leaves whatever server fields were last shown; the form still requires
    /// the user to save an IMAP account explicitly.
    ///
    /// An existing IMAP/SMTP account is never converted through the method
    /// chips: a native Google account has no endpoints to edit, and an IMAP
    /// edit keeps its backend. Conversion is the separate, gated
    /// `Switch to native Google` action so `can_switch_backend` and the
    /// `gmail.com` restriction always run first.
    pub fn choose_method(&mut self, method: AccountMethod) {
        if self.native {
            // A native account reconnects in place; it has no IMAP endpoints
            // and must not be silently converted through a method chip.
            return;
        }
        if self.editing.is_some() {
            self.method = AccountMethod::Imap;
            return;
        }
        self.method = method;
        self.test = TestState::Idle;
    }

    /// Convert the form into the API's account input. Ports are parsed here so
    /// a typo produces a field-level error before any network call.
    pub fn to_input(&self) -> Result<AccountInput, String> {
        let imap_port = parse_port("IMAP", &self.imap_port)?;
        let smtp_port = parse_port("SMTP", &self.smtp_port)?;
        let email = self.email.trim().to_string();
        let username = if self.username.trim().is_empty() {
            email.clone()
        } else {
            self.username.trim().to_string()
        };

        Ok(AccountInput {
            label: self.label.trim().to_string(),
            email,
            display_name: self.display_name.trim().to_string(),
            username,
            password: self.password.clone(),
            imap: pige_core::account::ServerConfig {
                host: self.imap_host.trim().to_string(),
                port: imap_port,
                security: self.imap_security,
            },
            smtp: pige_core::account::ServerConfig {
                host: self.smtp_host.trim().to_string(),
                port: smtp_port,
                security: self.smtp_security,
            },
        })
    }
}

impl Default for AccountForm {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) fn parse_port(name: &str, value: &str) -> Result<u16, String> {
    value
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(|| format!("{name} port must be a number between 1 and 65535"))
}

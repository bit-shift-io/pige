//! Platform boundary: the OS services the core needs but cannot implement
//! itself. Desktop, Android, and test adapters implement these traits and are
//! injected through [`crate::api::Config`]; nothing here depends on a UI.

#[cfg(target_os = "android")]
pub mod android;
pub mod backup;
pub mod fake;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod linux_notify;
pub mod opener;

use std::path::Path;

use futures::future::BoxFuture;

use crate::account::{Account, AccountId};
use crate::sync::NewMailSummary;
use crate::transport::{MailTransport, SmtpSender};

/// Platform operations surface failures as user-facing strings so callers can
/// forward them to the UI without downcasting adapter-specific errors.
pub type Result<T> = std::result::Result<T, String>;

/// Marker prefix for a credential store the OS cannot reach (for example no
/// Secret Service on a headless Linux session). Callers use
/// [`credentials_unavailable`] to offer an in-memory session password instead
/// of persisting anything.
pub const CREDENTIALS_UNAVAILABLE: &str = "credential store unavailable";

/// The typed error behind [`CREDENTIALS_UNAVAILABLE`]. The credential trait is
/// string-based at the platform boundary, so the prefix is the stable contract
/// while this type keeps adapter code honest.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{CREDENTIALS_UNAVAILABLE}: {0}")]
pub struct CredentialsUnavailable(pub String);

impl CredentialsUnavailable {
    pub fn into_message(self) -> String {
        self.to_string()
    }
}

/// Whether `error` means the persistent credential store is unreachable, in
/// which case credentials may be kept in memory for this process only.
pub fn credentials_unavailable(error: &str) -> bool {
    error.contains(CREDENTIALS_UNAVAILABLE)
}

/// The shape every secure-store key must have. It mirrors the Android
/// `CredentialStore` whitelist so a key accepted on one platform is accepted on
/// all of them. Account ids and staged `pending_<uuid>` keys both match it.
pub const CREDENTIAL_KEY_PATTERN: &str = "[A-Za-z0-9_-]{1,128}";

/// The maximum length of a secure-store key, derived from
/// [`CREDENTIAL_KEY_PATTERN`].
pub const MAX_CREDENTIAL_KEY_LEN: usize = 128;

/// Whether `key` is a safe secure-store key name. Staged pending credentials use
/// `pending_<attempt uuid>`; an account uses its id.
pub fn is_valid_credential_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_CREDENTIAL_KEY_LEN
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Password storage. Secrets live in the OS keychain (or an in-memory fake in
/// tests) and are deliberately kept out of the SQLite cache.
///
/// `set_session` is the fallback when the OS store reports
/// [`CredentialsUnavailable`]: the secret stays in process memory and is gone
/// when pige exits. It must never be written to SQLite.
pub trait CredentialStore: Send + Sync {
    fn get(&self, id: &AccountId) -> Result<Option<String>>;

    /// Read only the persistent entry, ignoring any session-only fallback. A
    /// lifecycle recovery path uses this to restore a credential with the same
    /// persistence it had before a switch.
    fn get_persistent(&self, id: &AccountId) -> Result<Option<String>> {
        self.get(id)
    }

    fn set(&self, id: &AccountId, secret: &str) -> Result<()>;
    fn delete(&self, id: &AccountId) -> Result<()>;

    fn set_session(&self, id: &AccountId, secret: &str) -> Result<()> {
        let _ = (id, secret);
        Err("this credential store does not support session-only passwords".to_string())
    }

    /// Store a process-memory secret without marking the account as having no
    /// persistent credential. Used when editing an existing account while the
    /// OS store is unavailable: an older persistent secret may still exist, so
    /// removal must not treat the account as session-only.
    fn set_transient(&self, id: &AccountId, secret: &str) -> Result<()> {
        self.set_session(id, secret)
    }

    fn delete_session(&self, id: &AccountId) -> Result<()> {
        let _ = id;
        Ok(())
    }
}

/// Delivers a notification for newly-arrived inbox mail.
pub trait Notifier: Send + Sync {
    fn notify(&self, mail: &NewMailSummary);
}

/// Opens files and URLs with the platform's default handler.
pub trait Opener: Send + Sync {
    fn open_file(&self, path: &Path) -> Result<()>;
    fn open_url(&self, url: &str) -> Result<()>;
}

/// The Android SAF document picker for attachment saves. The core never
/// selects an adapter itself — callers hand one in, and tests script a fake.
pub trait DocumentPicker: Send + Sync {
    /// Launch the system create-document picker for one attachment. `request`
    /// is echoed back with the picked target, so a result for a superseded
    /// dialog can be dropped.
    fn request_create_document(&self, request: &str, filename: &str, mime: &str) -> Result<()>;

    /// Launch the system open-document-tree picker for Save all.
    fn request_open_tree(&self, request: &str) -> Result<()>;

    /// Write `bytes` to a SAF target in one call. A create-document target is
    /// written in place; a tree target receives a document named `name`.
    /// Targets are used once and never stored.
    fn write_to_uri(&self, uri: &str, name: &str, mime: &str, bytes: &[u8]) -> Result<()>;
}

/// Builds network transports for one account. Kept in the platform layer so
/// password lookup, TLS setup, and future OAuth refresh stay out of the API
/// state; tests inject a scripted fake.
pub trait TransportFactory: Send + Sync {
    fn imap<'a>(&'a self, account: &'a Account) -> BoxFuture<'a, Result<Box<dyn MailTransport>>>;

    /// Open an IMAP connection with an explicitly supplied password. Account
    /// onboarding uses this so a connection test never has to persist the
    /// secret first. Adapters that do not keep a session password fall back to
    /// their normal lookup.
    fn imap_with_password<'a>(
        &'a self,
        account: &'a Account,
        password: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn MailTransport>>> {
        let _ = password;
        self.imap(account)
    }

    fn smtp<'a>(&'a self, account: &'a Account) -> BoxFuture<'a, Result<Box<dyn SmtpSender>>>;
}

/// Reads and writes configuration backups in the platform's Downloads folder.
/// Linux uses a plain directory; Android needs a `ContentResolver` (MediaStore),
/// so this can never be a bare file path in the core.
///
/// `available` reports whether there is a Downloads location at all; a shell
/// with no home directory reports `false` and the Advanced screen disables the
/// Backup and Restore rows rather than failing late.
pub trait BackupStore: Send + Sync {
    fn write(&self, name: &str, bytes: &[u8]) -> Result<()>;
    fn list(&self) -> Result<Vec<String>>;
    fn read(&self, name: &str) -> Result<Vec<u8>>;
    fn available(&self) -> bool;
}

//! The process-wide API state. UI shells and the Android bridge call these
//! functions; each mutation returns a fresh [`ModelSnapshot`] and emits a
//! [`CoreEvent`] for other subscribers.
//!
//! Locks are held only around synchronous SQLite work. Network waits happen
//! after the lock is released, and sync uses its own connection so a snapshot
//! never blocks behind a slow server.

pub mod accounts;
pub mod body;
pub mod contacts;
pub mod events;
pub mod mailbox;
pub mod mutations;
pub mod render;
pub mod snapshot;

mod maintenance;
pub use maintenance::*;
mod config_ops;
pub use config_ops::*;
mod account_ops;
pub use account_ops::*;
mod sync_ops;
pub use sync_ops::*;
mod prefetch;
pub use prefetch::*;
mod conversation;
pub use conversation::*;
mod outgoing;
pub use outgoing::*;
mod attachment_ops;
pub use attachment_ops::*;

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use futures::StreamExt;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::account::{
    Account, AccountId, AuthKind, MailBackend, ServerConfig, default_account_color,
    is_supported_account_color,
};
use crate::config::{self, ConfigDocument};
use crate::mail::{
    AttachmentPart, Folder, FolderId, FolderKind, MessageId, StoredMessage, ThreadAssigner,
    ThreadId, Uid, attachment_bytes, cache_attachment, check_attachment_size,
    safe_attachment_filename, sender_display, thread::participants_of,
};
use crate::platform::{
    BackupStore, CredentialStore, DocumentPicker, Notifier, Opener, TransportFactory,
};
use crate::providers::{
    OperationContext, ProviderCapabilities, ProviderFactory, ProviderSession, RemoteAttachmentId,
    SubmissionService, imap::ImapSubmission,
};
use crate::search::{SearchHit, SearchScope};
use crate::send::{
    self, OutboxEntry, OutboxId, OutgoingMessage, compose::forward_message,
    compose::reply_all_message, compose::reply_message,
};
use crate::store::{ImapCoords, PrefetchCandidate, Store};
use crate::sync::provider::{
    Pacing, WorkBudget, sync_account_paced as provider_sync_account_paced,
};
use crate::sync::scheduler::AccountScheduler;
use crate::transport::{RemoteFolder, UidRange};

use body::document_from_body;
use mailbox::{INTERACTIVE_TIMEOUT, SYNC_TIMEOUT, open_session, scheduler_message};

/// How many change pages one account sync pass may apply. IMAP pages one
/// mailbox at a time, so this must comfortably cover every tracked folder; the
/// pass deadline still bounds the pass.
const SYNC_PAGES: u32 = 64;

pub use crate::contacts::{RecipientQuery, RecipientSuggestion, SuggestionSource};
pub use crate::providers::{DeliveryClass, DeliveryClassification};
pub use crate::settings::{Settings, ThemeMode};
use crate::sync::NewMailSummary;
pub use crate::sync::history::LearningProgress;
pub use accounts::{
    answer_auth, await_platform_auth, begin_auth, begin_auth_with_username, can_switch_backend,
    cancel_auth, finish_auth, finish_auth_with_contacts, poll_platform_auth, resume_auth,
    switch_backend,
};
#[doc(hidden)]
pub use accounts::{
    clear_switch_crash, inject_switch_crash_after_config, inject_switch_crash_after_secret,
};
pub use contacts::{
    clear_learned_recipients, pause_learning, rebuild_learned_recipients,
    record_recipient_selection, set_contact_sync, suggest_recipients,
};
pub use events::{CoreEvent, attachment_destination_picked, back_pressed, subscribe};
pub use mutations::{
    RECONNECT_ERROR, archive_available, archive_thread, delete_permanently, mark_all_read,
    move_thread, set_read, trash_thread,
};
pub use snapshot::{
    AccountSection, AccountSummary, ContactSyncSummary, ConversationDetail, ConversationSummary,
    DeliveryPreview, FolderSummary, MessageBody, MessageSummary, ModelSnapshot, SyncStatus,
};

/// Database filename inside [`Config::data_dir`].
pub const DB_FILE_NAME: &str = "pige.db";
/// Conversations shown before the user asks for older mail.
const INITIAL_PAGE: u32 = 300;
/// Conversations added by one `load_older` call.
const PAGE_SIZE: u32 = 100;
/// Search hits returned to one query. One hit per conversation, so this is a
/// generous cap for the list screen.
const SEARCH_LIMIT: u32 = 100;
/// Headers fetched per folder on a first sync.
const SYNC_WINDOW: u32 = 300;
/// The largest message the background prefetch downloads, and the largest
/// IMAP message fetched whole. The reader itself is not gated on a message's
/// total size: attachments do not count against reading the text. A larger
/// IMAP message is read section by section (text only) by the provider.
/// This is separate from the sanitizer's 2 MiB HTML input cap.
pub(crate) const MAX_BODY_BYTES: u32 = 10 * 1024 * 1024;
const PREFETCH_LIMIT: u32 = 50;
const PREFETCH_CONCURRENCY: usize = 2;
/// Slack past a deadline for a pass to stop at a page boundary on its own.
const MAINTENANCE_GRACE: std::time::Duration = std::time::Duration::from_secs(10);
/// How long one prefetch body waits for a running sync page to release the
/// account before the pass gives up.
const PREFETCH_GATE_WAIT: std::time::Duration = std::time::Duration::from_secs(300);
/// Consecutive-ish failures after which a prefetch batch stops.
const PREFETCH_MAX_FAILURES: usize = 3;
static PREFETCH_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());
// Never reset on init/restore: an older task may still deliver its snapshot.
static SNAPSHOT_REVISION: AtomicU64 = AtomicU64::new(1);

/// The result of submitting a message: the refreshed cache view plus whether it
/// is still waiting in the outbox for a network connection.
#[derive(Debug, Clone)]
pub struct SendOutcome {
    pub snapshot: ModelSnapshot,
    pub queued: bool,
}

/// The result of a configuration change that also replaces settings (restore
/// and factory reset). Settings are not part of [`ModelSnapshot`], so the shell
/// needs them here to refresh the theme and reschedule background sync.
#[derive(Debug, Clone)]
pub struct ConfigOutcome {
    pub snapshot: ModelSnapshot,
    pub settings: Settings,
    /// Non-fatal problems, such as a password that could not be cleared after
    /// a restore or reset. The shell appends these to its result message.
    pub warnings: Vec<String>,
}

/// Everything the core needs from the host process. Built once per process by
/// the desktop or Android shell and handed to [`init`].
#[derive(Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    /// Where `pige.json` lives (`$XDG_CONFIG_HOME/bitshift/pige` on Linux, an
    /// app-private directory on Android).
    pub config_dir: PathBuf,
    pub credentials: Arc<dyn CredentialStore>,
    pub notifier: Arc<dyn Notifier>,
    pub opener: Arc<dyn Opener>,
    /// Provider sessions for mailbox read, sync, and mutation work. The API
    /// dispatches every such operation through this factory and never touches a
    /// protocol transport for them.
    pub providers: Arc<dyn ProviderFactory>,
    /// Protocol factory retained only for SMTP submission and account
    /// connection testing until provider submission lands; mailbox reads and
    /// mutations do not use it.
    pub transport: Arc<dyn TransportFactory>,
    /// Reads and writes configuration backups in the platform's Downloads.
    pub backups: Arc<dyn BackupStore>,
    /// Interactive authentication for providers whose adapters are registered.
    /// `None` until a native adapter is wired; the IMAP/SMTP onboarding form
    /// still uses its explicit password field.
    pub auth: Option<Arc<AsyncMutex<Box<dyn crate::auth::AuthenticationService>>>>,
}

/// User-supplied fields when adding an account. The id and sort order are
/// assigned by the core; the password goes to the credential store, never to
/// SQLite.
#[derive(Clone)]
pub struct AccountInput {
    pub label: String,
    pub email: String,
    pub display_name: String,
    pub username: String,
    pub password: String,
    pub imap: ServerConfig,
    pub smtp: ServerConfig,
}

impl std::fmt::Debug for AccountInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AccountInput")
            .field("label", &self.label)
            .field("email", &self.email)
            .field("display_name", &self.display_name)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("imap", &self.imap)
            .field("smtp", &self.smtp)
            .finish()
    }
}

impl AccountInput {
    /// Validate the fields needed to create an account. The UI calls this via
    /// [`test_account`], and `add_account` re-checks it so no shell can bypass
    /// the rules.
    pub fn validate(&self) -> Result<(), String> {
        self.validate_with_password(true)
    }

    /// Edits may leave the password blank to keep the stored secret.
    fn validate_for_edit(&self) -> Result<(), String> {
        self.validate_with_password(false)
    }

    fn validate_with_password(&self, require_password: bool) -> Result<(), String> {
        if self.label.trim().is_empty() {
            return Err("Account label is required".to_string());
        }
        let email = self.email.trim();
        if email.is_empty() {
            return Err("Email address is required".to_string());
        }
        let Some((local, domain)) = email.split_once('@') else {
            return Err("Email address is not valid".to_string());
        };
        if local.is_empty() || domain.is_empty() || domain.contains('@') {
            return Err("Email address is not valid".to_string());
        }
        if self.username.trim().is_empty() {
            return Err("Username is required".to_string());
        }
        if require_password && self.password.is_empty() {
            return Err("Password is required".to_string());
        }
        if self.imap.host.trim().is_empty() {
            return Err("IMAP host is required".to_string());
        }
        if self.imap.port == 0 {
            return Err("IMAP port is required".to_string());
        }
        if self.smtp.host.trim().is_empty() {
            return Err("SMTP host is required".to_string());
        }
        if self.smtp.port == 0 {
            return Err("SMTP port is required".to_string());
        }
        Ok(())
    }

    /// Build an IMAP/SMTP account. The legacy input is an IMAP-only onboarding
    /// wrapper; native backends are never produced from it.
    fn into_account(self, id: AccountId, sort_order: i64) -> Account {
        Account {
            id,
            label: self.label.trim().to_string(),
            email: self.email.trim().to_string(),
            display_name: self.display_name.trim().to_string(),
            backend: MailBackend::ImapSmtp {
                username: if self.username.trim().is_empty() {
                    self.email.trim().to_string()
                } else {
                    self.username.trim().to_string()
                },
                imap: self.imap,
                smtp: self.smtp,
                auth: AuthKind::Password,
            },
            contact_sources: Vec::new(),
            sort_order,
            color: Some(default_account_color(sort_order).to_string()),
        }
    }
}

struct AppState {
    config: Config,
    store: Arc<Store>,
    /// Cancels live account work and durably increments generations. Shared
    /// through the same `Store` handle as `store`.
    sessions: Arc<crate::auth::AccountSessionManager>,
    /// The authoritative accounts and settings document. The SQLite accounts
    /// table is a derived mirror kept only so cascade deletes and joins work.
    config_doc: ConfigDocument,
    /// `<config_dir>/pige.json`.
    config_path: PathBuf,
    /// A one-time message for the shell (for example a quarantined document),
    /// taken with [`take_startup_warning`].
    startup_warning: Option<String>,
    /// Set when the document exists but could not be read. Saves are refused so
    /// an unreadable configuration is never overwritten.
    config_writes_blocked: bool,
    selected_folder: Option<FolderId>,
    unified_selected: bool,
    conversation_limit: u32,
    selected_conversation: Option<ConversationDetail>,
    open_generation: u64,
    prefetch_generation: u64,
    /// Last search query, scope, results, and the generation used to reject
    /// slower completions from an older query.
    search: SearchState,
    /// `Some(true/false)` once a server backfill has probed for older mail;
    /// `None` means fall back to comparing the server total with the cache.
    server_more: Option<bool>,
    /// Provider-neutral capabilities observed during the last sync, per account.
    /// Used by the UI to decide which mutation actions to offer.
    capabilities: HashMap<AccountId, ProviderCapabilities>,
    /// Serializes an account's remote-read/apply sequences so a sync and a
    /// mutation cannot interleave.
    scheduler: Arc<AccountScheduler>,
    status: SyncStatus,
    events: broadcast::Sender<CoreEvent>,
}

/// Search state shared between the API and snapshots. Every new request takes a
/// generation; only the completion matching the newest generation is committed.
#[derive(Debug, Default)]
struct SearchState {
    generation: u64,
    query: String,
    scope: SearchScope,
    results: Vec<SearchHit>,
}

impl SearchState {
    fn begin(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    /// Commit a completed search unless a newer one has started.
    fn complete(
        &mut self,
        generation: u64,
        query: String,
        scope: SearchScope,
        results: Vec<SearchHit>,
    ) -> bool {
        if generation != self.generation {
            return false;
        }
        self.query = query;
        self.scope = scope;
        self.results = results;
        true
    }
}

impl AppState {
    fn invalidate_open(&mut self) {
        self.open_generation = self.open_generation.wrapping_add(1);
    }

    /// Replace the account list, persisting the document first and then
    /// rebuilding the SQLite mirror. A failure leaves the in-memory document
    /// exactly as it was, so the UI cannot show an account the disk does not
    /// have. Callers own any credential rollback.
    fn replace_accounts(&mut self, accounts: Vec<Account>) -> Result<(), String> {
        self.ensure_writable()?;
        let previous = self.config_doc.accounts.clone();
        self.config_doc.accounts = accounts;
        if let Err(error) = config::save(&self.config_path, &self.config_doc) {
            self.config_doc.accounts = previous;
            return Err(format!("save configuration: {error}"));
        }
        if let Err(error) = self.store.sync_accounts(&self.config_doc.accounts) {
            // The document is durable but the mirror failed; put the document
            // back so the two cannot disagree after a restart.
            self.config_doc.accounts = previous;
            let _ = config::save(&self.config_path, &self.config_doc);
            return Err(format!("update account cache: {error}"));
        }
        self.prefetch_generation = self.prefetch_generation.wrapping_add(1);
        Ok(())
    }

    /// Refuse configuration writes when `pige.json` exists but could not be
    /// read, so the unreadable file is never overwritten.
    fn ensure_writable(&self) -> Result<(), String> {
        if self.config_writes_blocked {
            return Err(
                "the configuration file could not be read and will not be overwritten".to_string(),
            );
        }
        Ok(())
    }

    fn ensure_selection(&mut self) {
        if self.selected_folder.is_some() || self.unified_selected {
            return;
        }
        let Ok(accounts) = self.store.accounts() else {
            return;
        };
        if accounts.is_empty() {
            return;
        }

        // The unified inbox is the default once at least one account exists.
        // Its conversation list is resolved from every account's Inbox.
        self.unified_selected = true;
    }

    /// Read the current view from the store. The store returns everything in one
    /// read transaction so a concurrent sync cannot interleave sections,
    /// folders, and conversations. Store errors degrade to an empty view rather
    /// than failing a UI refresh.
    fn build_snapshot(&self) -> ModelSnapshot {
        let revision = SNAPSHOT_REVISION.fetch_add(1, Ordering::Relaxed);
        let limit = self.conversation_limit.max(1);
        let view =
            match self
                .store
                .view(self.selected_folder.as_ref(), self.unified_selected, limit)
            {
                Ok(view) => view,
                Err(error) => {
                    log::warn!("read snapshot view: {error}");
                    return ModelSnapshot {
                        revision,
                        status: self.status.clone(),
                        unified_selected: self.unified_selected,
                        search_query: self.search.query.clone(),
                        search_scope: self.search.scope.clone(),
                        search_results: self.search.results.clone(),
                        ..ModelSnapshot::default()
                    };
                }
            };

        let mut accounts = Vec::with_capacity(view.sections.len());
        let mut sections = Vec::with_capacity(view.sections.len());
        let mut unified_inbox_unread = 0;

        // The SQLite account mirror does not carry presentation-only fields, so
        // resolve colours from the authoritative configuration document.
        let account_colors: HashMap<&str, &str> = self
            .config_doc
            .accounts
            .iter()
            .map(|account| (account.id.0.as_str(), account.resolved_color()))
            .collect();

        for section in view.sections {
            let mut section_unread = 0;
            let mut folder_summaries = Vec::with_capacity(section.folders.len());
            let mut folders: Vec<_> = section
                .folders
                .into_iter()
                .filter(|folder| !crate::mail::is_hidden_container(&folder.name))
                .collect();
            folders.sort_by_cached_key(|folder| {
                crate::mail::folder_order(&folder.name, folder.delimiter.as_deref(), folder.kind)
            });
            let last_opened: HashMap<FolderId, i64> = self
                .store
                .folder_last_opened(&section.account.id)
                .map(|rows| rows.into_iter().collect())
                .unwrap_or_default();
            let ids: Vec<(FolderId, FolderKind)> = folders
                .iter()
                .map(|folder| (folder.id.clone(), folder.kind))
                .collect();
            let recent = crate::mail::recent_folders(&ids, &last_opened, now_unix());
            for folder in folders {
                section_unread += folder.unread;
                if folder.kind == FolderKind::Inbox {
                    unified_inbox_unread += folder.unread;
                }
                folder_summaries.push(FolderSummary {
                    name: crate::mail::folder_display_name(
                        &folder.name,
                        folder.delimiter.as_deref(),
                    ),
                    recent: recent.contains(&folder.id),
                    id: folder.id,
                    kind: folder.kind,
                    unread: folder.unread,
                });
            }

            // Provider availability is a build/registry property, not a reason
            // to hide or quarantine an account. A native account restored into a
            // build without its adapter stays visible with a readable reason.
            let configured = self
                .config_doc
                .accounts
                .iter()
                .find(|candidate| candidate.id == section.account.id);
            let provider = configured
                .map(|account| account.provider_id().as_str().to_string())
                .unwrap_or_default();
            let available = configured
                .is_some_and(|account| self.config.providers.supports(&account.provider_id()));
            let unavailable_reason = if available {
                None
            } else if configured.is_some() {
                Some(format!(
                    "the `{provider}` provider is not available in this build"
                ))
            } else {
                Some("this account is not present in the saved configuration".to_string())
            };

            // `scanned` resets with each snapshot generation and counts page
            // changes, so show the actual distinct cached contacts instead.
            // One aggregate query; the rows themselves are never loaded here.
            let cached_contacts = self
                .store
                .contact_counts(&section.account.id)
                .unwrap_or_default();

            let mut contact_sources = self
                .store
                .contact_source_states(&section.account.id)
                .unwrap_or_default()
                .into_iter()
                .map(|(source, state)| ContactSyncSummary {
                    cached: cached_contacts.get(&source).copied().unwrap_or(0),
                    source,
                    enabled: state.enabled,
                    scanned: state.scanned,
                    complete: state.complete,
                })
                .collect::<Vec<_>>();
            for configured in &section.account.contact_sources {
                if !contact_sources
                    .iter()
                    .any(|summary| summary.source == configured.id)
                {
                    contact_sources.push(ContactSyncSummary {
                        cached: cached_contacts.get(&configured.id).copied().unwrap_or(0),
                        source: configured.id.clone(),
                        enabled: configured.enabled,
                        scanned: 0,
                        complete: false,
                    });
                }
            }
            contact_sources.sort_by(|left, right| left.source.cmp(&right.source));

            accounts.push(AccountSummary {
                id: section.account.id.clone(),
                label: section.account.label.clone(),
                email: section.account.email.clone(),
                unread: section_unread,
                color: account_colors
                    .get(section.account.id.0.as_str())
                    .copied()
                    .unwrap_or_else(|| section.account.resolved_color())
                    .to_string(),
                learning_paused: self
                    .store
                    .learning_state(&section.account.id)
                    .map(|state| state.paused)
                    .unwrap_or(false),
                contact_sources,
                provider: provider.clone(),
                available,
                unavailable_reason,
            });
            sections.push(AccountSection {
                account_id: section.account.id.clone(),
                label: section.account.label,
                email: section.account.email,
                unread: section_unread,
                capabilities: self
                    .capabilities
                    .get(&section.account.id)
                    .copied()
                    .unwrap_or_default(),
                folders: folder_summaries,
            });
        }

        let selected_folder = self.selected_folder.clone();
        let cached_has_older = view.selected_total > view.selected_cached;
        let has_server_more = self.server_more.unwrap_or(cached_has_older);
        // Server backfill for a merged inbox is deferred; the cached page still
        // knows whether another page exists locally.
        let has_more = view.has_more_local || (!self.unified_selected && has_server_more);

        let conversations = view
            .conversations
            .into_iter()
            .map(|conversation| ConversationSummary {
                thread_id: conversation.thread_id,
                account_id: conversation.account_id,
                subject: conversation.subject,
                sender: conversation.sender,
                snippet: conversation.snippet,
                date: conversation.date,
                unread: conversation.unread > 0,
                message_count: conversation.message_count,
                has_attachments: conversation.has_attachments,
            })
            .collect();

        let drafts = self.store.outbox_drafts(None).unwrap_or_default();

        ModelSnapshot {
            revision,
            accounts,
            sections,
            unified_inbox_unread,
            unified_selected: self.unified_selected,
            selected_folder,
            conversations,
            selected_conversation: self.selected_conversation.clone(),
            search_query: self.search.query.clone(),
            search_scope: self.search.scope.clone(),
            search_results: self.search.results.clone(),
            status: self.status.clone(),
            has_more,
            drafts,
            available_providers: self
                .config
                .providers
                .registered()
                .into_iter()
                .map(|id| id.as_str().to_string())
                .collect(),
        }
    }
}

static STATE: Mutex<Option<AppState>> = Mutex::new(None);

/// Serializes sync runs so overlapping calls cannot double-fetch the same UIDs
/// or race SQLite writes. Held across network awaits, so it is a tokio mutex.
static SYNC_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

fn lock_state() -> MutexGuard<'static, Option<AppState>> {
    // A panic in one operation must not wedge every later call; recover the
    // guarded state instead of propagating poisoning.
    STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Clear the global state. Intended for test isolation only; production shells
/// call [`init`] exactly once and should not use this.
#[doc(hidden)]
pub fn reset_for_tests() {
    *lock_state() = None;
    // A test must not inherit a stopped worker from an earlier test.
    let mut gate = MAINTENANCE_CANCEL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    gate.token = None;
    gate.stop_pending = false;
}

fn database_path(data_dir: &Path) -> PathBuf {
    data_dir.join(DB_FILE_NAME)
}

/// Open and migrate the cache, then install the global state. Returns an error
/// if the process is already initialized; tests call [`reset_for_tests`] first.
pub fn init(config: Config) -> Result<(), String> {
    if lock_state().is_some() {
        return Err("pige api is already initialized".to_string());
    }

    // Android's `AndroidPaths::load` returns empty paths when app storage is
    // unavailable; refuse them rather than writing `pige.db` to the process
    // working directory.
    if config.data_dir.as_os_str().is_empty()
        || config.cache_dir.as_os_str().is_empty()
        || config.config_dir.as_os_str().is_empty()
    {
        return Err("data, cache, and configuration directories must not be empty".to_string());
    }

    std::fs::create_dir_all(&config.data_dir)
        .map_err(|error| format!("create data dir: {error}"))?;
    std::fs::create_dir_all(&config.cache_dir)
        .map_err(|error| format!("create cache dir: {error}"))?;

    let store = Arc::new(
        Store::open(database_path(&config.data_dir))
            .map_err(|error| format!("open store: {error}"))?,
    );
    store
        .migrate()
        .map_err(|error| format!("migrate store: {error}"))?;
    let sessions = Arc::new(crate::auth::AccountSessionManager::new(store.clone()));

    // Drop pending-auth rows and staged references left by a previous run so an
    // abandoned attempt cannot leak a protected secret.
    {
        let secrets = crate::auth::CredentialSecretRepository::with_gate(
            config.credentials.clone(),
            store.clone(),
        );
        if let Err(error) = crate::auth::sweep_expired_pending_auth(&store, &secrets) {
            log::warn!("sweep expired pending authentication: {error}");
        }
    }

    let config_path = config::document_path(&config.config_dir);
    let (mut config_doc, startup_warning, writes_blocked) =
        load_or_migrate_document(&store, &config_path);

    // Finish or roll back any backend switch interrupted by a crash. This runs
    // after the document is loaded and before the state is installed, so the
    // configuration and the protected credential are always a consistent pair
    // when the first snapshot is built.
    let mut startup_warning = startup_warning;
    if !writes_blocked {
        match accounts::recover_switch_intents(
            &store,
            &config.credentials,
            &config_path,
            &mut config_doc,
        ) {
            Ok(warnings) => {
                if !warnings.is_empty() {
                    let text = warnings.join(" ");
                    startup_warning = Some(match startup_warning {
                        Some(existing) => format!("{existing} {text}"),
                        None => text,
                    });
                }
            }
            Err(error) => {
                log::warn!("recover interrupted backend switch: {error}");
                let text = format!("An interrupted account switch could not be completed: {error}");
                startup_warning = Some(match startup_warning {
                    Some(existing) => format!("{existing} {text}"),
                    None => text,
                });
            }
        }
    } else if store
        .switch_intents()
        .map(|intents| !intents.is_empty())
        .unwrap_or(false)
    {
        log::warn!("an interrupted backend switch is pending but configuration writes are blocked");
    }

    // A rollback backup without a surviving intent can only be an orphan (for
    // example a crash between the intent delete and the reference discard, or a
    // historical bug). Remove it for every account we can name so no protected
    // secret outlives its switch.
    accounts::sweep_orphaned_switch_references(&store, &config.credentials, &config_doc.accounts);

    let sender = events::sender().clone();
    let mut state = AppState {
        config,
        store,
        sessions,
        config_doc,
        config_path,
        startup_warning,
        config_writes_blocked: writes_blocked,
        selected_folder: None,
        unified_selected: false,
        conversation_limit: INITIAL_PAGE,
        selected_conversation: None,
        open_generation: 0,
        prefetch_generation: 0,
        search: SearchState::default(),
        server_more: None,
        capabilities: HashMap::new(),
        scheduler: Arc::new(AccountScheduler::new()),
        status: SyncStatus::Idle,
        events: sender.clone(),
    };
    state.ensure_selection();

    // Install the state first, then clear any subscriber backlog. The warning
    // waits in `startup_warning` for the shell to take it: sending it on the
    // event channel here would drop it, because the shell subscribes after
    // `init` returns.
    *lock_state() = Some(state);
    let _ = sender.send(CoreEvent::SnapshotChanged);
    Ok(())
}

/// Read the configuration document, or create it: from the SQLite cache on a
/// fresh install, and after quarantining an unreadable file. Returns the
/// document, a warning for the shell, and whether writes must be blocked
/// because a file exists that could not be read (so it is never overwritten).
fn load_or_migrate_document(store: &Store, path: &Path) -> (ConfigDocument, Option<String>, bool) {
    match config::load(path) {
        Ok(Some(doc)) => {
            if let Err(error) = store.sync_accounts(&doc.accounts) {
                log::warn!("sync account mirror from configuration: {error}");
            }
            (doc, None, false)
        }
        Ok(None) => {
            let doc = document_from_store(store);
            match config::save(path, &doc) {
                Ok(()) => {
                    // The document now owns settings; drop the legacy row.
                    let _ = crate::settings::clear_settings(store);
                    (doc, None, false)
                }
                Err(error) => {
                    log::warn!("write configuration document: {error}");
                    (
                        doc,
                        Some(format!(
                            "Could not write the configuration file ({error}); changes will not be saved."
                        )),
                        true,
                    )
                }
            }
        }
        Err(config::ConfigError::Json(error)) => {
            log::warn!("unreadable configuration: {error}");
            let doc = document_from_store(store);
            match config::quarantine(path) {
                Ok(_) => {
                    let _ = config::save(path, &doc);
                    let _ = crate::settings::clear_settings(store);
                    (
                        doc,
                        Some(
                            "The saved configuration could not be read and was set aside; pige started from its cache."
                                .to_string(),
                        ),
                        false,
                    )
                }
                Err(quarantine_error) => {
                    // Could not move the bad file aside; leave it and refuse
                    // to overwrite it.
                    log::warn!("quarantine configuration: {quarantine_error}");
                    (
                        doc,
                        Some(format!(
                            "The saved configuration could not be read ({error}) and could not be set aside ({quarantine_error}); changes will not be saved."
                        )),
                        true,
                    )
                }
            }
        }
        Err(config::ConfigError::TooNew { found, supported }) => {
            // The file was written by a newer build. Leave it exactly as it is
            // (never quarantine or overwrite it) and refuse every later write.
            log::warn!("configuration format {found} is newer than supported {supported}");
            let doc = document_from_store(store);
            (
                doc,
                Some(format!(
                    "The configuration file was written by a newer version of pige (format {found}; this build supports {supported}); changes will not be saved."
                )),
                true,
            )
        }
        Err(config::ConfigError::Io(error)) => {
            // The file exists but could not be read. Leave it untouched and
            // refuse to overwrite it on any later write.
            log::warn!("could not read configuration: {error}");
            let doc = document_from_store(store);
            (
                doc,
                Some(format!(
                    "Could not read the configuration file ({error}); changes will not be saved."
                )),
                true,
            )
        }
        Err(config::ConfigError::NoRoot) => {
            let doc = document_from_store(store);
            (
                doc,
                Some("No configuration directory is available.".to_string()),
                true,
            )
        }
    }
}

/// Build a document from the existing SQLite cache, for the one-time upgrade
/// from the pre-config-document layout.
fn document_from_store(store: &Store) -> ConfigDocument {
    ConfigDocument {
        version: config::CURRENT_VERSION,
        accounts: store.accounts().unwrap_or_default(),
        settings: crate::settings::load_settings(store),
        blocked_senders: Vec::new(),
    }
}

/// The current view, built from the cache and the current selection.
pub fn snapshot() -> ModelSnapshot {
    let guard = lock_state();
    match guard.as_ref() {
        Some(state) => state.build_snapshot(),
        None => ModelSnapshot::default(),
    }
}

/// Whether this build's registry can open `provider`. The onboarding UI uses
/// this rather than probing the network; it keeps native actions disabled until
/// an adapter is registered.
pub fn provider_available(provider: &str) -> Result<bool, String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| not_initialized_message().to_string())?;
    Ok(state
        .config
        .providers
        .supports(&crate::providers::ProviderId::from(provider)))
}

/// Whether [`init`] has installed the process-wide state.
pub fn is_initialized() -> bool {
    lock_state().is_some()
}

/// Take the one-time start-up warning (for example a quarantined
/// configuration), so the shell can show it. Returns `None` once taken and on
/// every later call.
pub fn take_startup_warning() -> Option<String> {
    let mut guard = lock_state();
    guard
        .as_mut()
        .and_then(|state| state.startup_warning.take())
}

/// Durable local-learning progress for one account. This is read-only and never
/// opens a provider, so the UI can show how much history is still to learn.
pub fn learning_progress(account: &AccountId) -> Result<LearningProgress, String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    if !state
        .config_doc
        .accounts
        .iter()
        .any(|configured| &configured.id == account)
    {
        return Err(format!("unknown account {account}"));
    }
    crate::sync::history::learning_progress(&state.store, account)
        .map_err(|error| format!("read learning progress: {error}"))
}

/// Opportunistically learn more header history for one account while the app is
/// open.
///
/// This is the foreground counterpart to the small slice that runs after each
/// sync. It uses [`foreground_budget`](crate::sync::history::foreground_budget),
/// so it stops after a bounded number of pages (or the foreground deadline) and
/// the next call resumes from the durable checkpoint. It never inserts history
/// into the visible cache and never emits a new-mail notification. A caller
/// that cannot get one of the process-wide account slots returns the durable
/// progress without doing provider work.
pub async fn learn_history_now(account: &AccountId) -> Result<LearningProgress, String> {
    let (config, store, sessions, scheduler, account) = {
        let guard = lock_state();
        let state = guard
            .as_ref()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        let account = state
            .config_doc
            .accounts
            .iter()
            .find(|configured| &configured.id == account)
            .cloned()
            .ok_or_else(|| format!("unknown account {account}"))?;
        (
            state.config.clone(),
            state.store.clone(),
            state.sessions.clone(),
            state.scheduler.clone(),
            account,
        )
    };

    let ctx = sessions
        .context(
            &account.id,
            crate::sync::history::HISTORY_FOREGROUND_TIMEOUT,
        )
        .map_err(|error| format!("{}: {}", account.label, error.safe_message))?;
    crate::sync::history::learn_account_slice(
        &store,
        &config.providers,
        &account,
        &ctx,
        crate::sync::history::foreground_budget(),
        &scheduler,
    )
    .await
    .map_err(|error| format!("{}: {}", account.label, error.safe_message))
}

/// Search cached mail for the search screen. The SQLite scan runs on a
/// blocking worker with its own connection, so a long query never stalls the
/// UI thread or the global state lock. Results are also stored in the snapshot
/// and announced with [`CoreEvent::SearchChanged`].
pub async fn search_mail(query: &str, scope: SearchScope) -> Result<Vec<SearchHit>, String> {
    let query = query.trim().to_string();
    let (data_dir, sender, generation) = {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        let generation = state.search.begin();
        (
            state.config.data_dir.clone(),
            state.events.clone(),
            generation,
        )
    };

    let hits = if query.is_empty() {
        Vec::new()
    } else {
        let search_query = query.clone();
        let search_scope = scope.clone();
        tokio::task::spawn_blocking(move || {
            let store = Store::open(database_path(&data_dir))
                .map_err(|error| format!("open search store: {error}"))?;
            crate::search::search(&store, &search_query, &search_scope, SEARCH_LIMIT)
                .map_err(|error| format!("search mail: {error}"))
        })
        .await
        .map_err(|error| format!("search task: {error}"))??
    };

    let applied = {
        let mut guard = lock_state();
        guard.as_mut().is_some_and(|state| {
            state
                .search
                .complete(generation, query, scope, hits.clone())
        })
    };
    if applied {
        let _ = sender.send(CoreEvent::SearchChanged);
    }
    Ok(hits)
}

/// The user-facing error when a captured context is gone (removed account or
/// uninitialized state), shared by the API's orchestration modules.
pub(crate) fn not_initialized_message() -> String {
    "pige api is not initialized".to_string()
}

/// Unix seconds, UTC, for the body cache's `fetched_at`.
pub(crate) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_names_are_numbered_instead_of_replaced() {
        let taken = ["a.pdf", "a (1).pdf", "notes"];
        let is_taken = |name: &str| taken.contains(&name);
        assert_eq!(unique_file_name("b.pdf", is_taken), "b.pdf");
        assert_eq!(unique_file_name("a.pdf", is_taken), "a (2).pdf");
        assert_eq!(unique_file_name("notes", is_taken), "notes (1)");
        assert_eq!(
            unique_file_name(".bashrc", |n| n == ".bashrc"),
            ".bashrc (1)"
        );
    }

    fn hit(thread: &str) -> SearchHit {
        SearchHit {
            thread_id: ThreadId(thread.into()),
            account_id: AccountId("account".into()),
            subject: thread.into(),
            sender: "sender".into(),
            date: 1,
        }
    }

    #[test]
    fn an_older_search_completion_cannot_replace_newer_state() {
        let mut search = SearchState::default();
        let older = search.begin();
        let newer = search.begin();

        assert!(!search.complete(
            older,
            "older".into(),
            SearchScope::AllAccounts,
            vec![hit("older")],
        ));
        assert_eq!(search.query, "");
        assert!(search.results.is_empty());

        assert!(search.complete(
            newer,
            "newer".into(),
            SearchScope::Folder(FolderId("folder".into())),
            vec![hit("newer")],
        ));
        assert_eq!(search.query, "newer");
        assert_eq!(search.scope, SearchScope::Folder(FolderId("folder".into())));
        assert_eq!(search.results[0].thread_id, ThreadId("newer".into()));
    }

    #[test]
    fn the_latest_search_completion_commits_its_results() {
        let mut search = SearchState::default();
        let generation = search.begin();

        assert!(search.complete(
            generation,
            "query".into(),
            SearchScope::AllAccounts,
            vec![hit("thread")],
        ));
        assert_eq!(search.query, "query");
        assert_eq!(search.results.len(), 1);
    }

    #[test]
    fn cached_path_outside_the_attachments_root_is_rejected() {
        let dir = tempfile::TempDir::new().unwrap();
        let cache = dir.path();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, b"secret").unwrap();

        assert!(verified_cached_attachment(cache, &outside).is_none());
    }

    #[test]
    fn cached_path_with_parent_traversal_is_rejected() {
        let dir = tempfile::TempDir::new().unwrap();
        let cache = dir.path();
        let root = cache.join("attachments");
        std::fs::create_dir_all(&root).unwrap();
        let outside = cache.join("outside.txt");
        std::fs::write(&outside, b"secret").unwrap();

        let traversal = root.join("..").join("outside.txt");
        assert!(traversal.starts_with(&root));
        assert!(verified_cached_attachment(cache, &traversal).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn cached_symlink_escaping_the_attachments_root_is_rejected() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::TempDir::new().unwrap();
        let cache = dir.path();
        let root = cache.join("attachments");
        std::fs::create_dir_all(&root).unwrap();
        let outside = cache.join("outside.txt");
        std::fs::write(&outside, b"secret").unwrap();
        let link = root.join("link.txt");
        symlink(&outside, &link).unwrap();

        assert!(link.is_file(), "the symlink resolves to a regular file");
        assert!(verified_cached_attachment(cache, &link).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn cache_attachment_replaces_a_symlink_instead_of_following_it() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::TempDir::new().unwrap();
        let cache = dir.path();
        let message = MessageId("message-1".to_string());
        let part = AttachmentPart {
            part_id: "2".to_string(),
            filename: "report.pdf".to_string(),
            content_type: "application/pdf".to_string(),
            size: 3,
            content_id: None,
            disposition: crate::mail::AttachmentDisposition::Attachment,
        };

        let directory = cache.join("attachments/message-1/2");
        std::fs::create_dir_all(&directory).unwrap();
        let target = dir.path().join("outside.txt");
        std::fs::write(&target, b"keep").unwrap();
        let planted = directory.join("report.pdf");
        symlink(&target, &planted).unwrap();

        let path = cache_attachment(cache, &message, &part, b"new").expect("cache attachment");

        assert_eq!(path, planted);
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert!(
            !std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    }

    fn bounded_config(transport: Arc<dyn crate::platform::TransportFactory>) -> Config {
        Config {
            data_dir: std::path::PathBuf::from("unused"),
            cache_dir: std::path::PathBuf::from("unused"),
            config_dir: std::path::PathBuf::from("unused"),
            credentials: Arc::new(crate::platform::fake::FakeCredentials::default()),
            notifier: Arc::new(crate::platform::fake::FakeNotifier::default()),
            opener: Arc::new(crate::platform::fake::FakeOpener::default()),
            providers: Arc::new(crate::providers::fake::FakeProviderFactory::new()),
            transport,
            backups: Arc::new(crate::platform::fake::FakeBackupStore::new()),
            auth: None,
        }
    }

    fn bounded_account() -> crate::account::Account {
        use crate::account::{MailBackend, Security, ServerConfig};
        crate::account::Account {
            id: AccountId("acc-backfill-deadline".to_string()),
            label: "IMAP".to_string(),
            email: "ada@example.com".to_string(),
            display_name: "Ada".to_string(),
            backend: MailBackend::imap_smtp(
                "ada@example.com",
                ServerConfig {
                    host: "imap.example.com".to_string(),
                    port: 993,
                    security: Security::Tls,
                },
                ServerConfig {
                    host: "smtp.example.com".to_string(),
                    port: 465,
                    security: Security::Tls,
                },
            ),
            contact_sources: Vec::new(),
            sort_order: 0,
            color: None,
        }
    }

    #[tokio::test]
    async fn bounded_operation_stops_at_the_deadline() {
        let ctx = OperationContext::with_timeout(
            AccountId("a".to_string()),
            1,
            std::time::Duration::from_millis(20),
        );
        let started = std::time::Instant::now();
        let result: Result<(), String> = bounded_operation(&ctx, std::future::pending()).await;
        assert_eq!(result.unwrap_err(), "operation deadline exceeded");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[tokio::test]
    async fn bounded_operation_stops_on_cancellation() {
        let ctx = OperationContext::with_timeout(
            AccountId("a".to_string()),
            1,
            std::time::Duration::from_secs(60),
        );
        ctx.cancellation.cancel();
        let result: Result<(), String> = bounded_operation(&ctx, std::future::pending()).await;
        assert_eq!(result.unwrap_err(), "operation cancelled");
    }

    /// A stalled IMAP server must not let the legacy "load older" path hold the
    /// account gate past the operation deadline.
    #[tokio::test]
    async fn stalled_backfill_is_bounded_by_the_operation_deadline() {
        use std::collections::HashMap;

        use crate::mail::{Folder, FolderKind};
        use crate::platform::fake::FakeTransportFactory;
        use crate::transport::{FakeTransport, FolderState, RemoteFolder};

        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("pige.db")).expect("store");
        store.migrate().expect("migrate");

        let account = bounded_account();
        let folder = Folder {
            id: FolderId("inbox".to_string()),
            account_id: account.id.clone(),
            name: "INBOX".to_string(),
            delimiter: Some("/".to_string()),
            kind: FolderKind::Inbox,
            unread: 0,
            total: 1,
            uidvalidity: Some(1),
            uidnext: Some(2),
        };

        let factory = Arc::new(FakeTransportFactory::default());
        factory.add_transport(
            account.id.clone(),
            FakeTransport {
                folders: vec![RemoteFolder {
                    name: "INBOX".to_string(),
                    delimiter: Some("/".to_string()),
                    kind: FolderKind::Inbox,
                    selectable: true,
                }],
                states: HashMap::from([(
                    "INBOX".to_string(),
                    FolderState {
                        uidvalidity: 1,
                        uidnext: 2,
                        exists: 1,
                        highest_modseq: None,
                    },
                )]),
                // The header fetch after SELECT never completes.
                fetch_headers_pause: Some(Arc::new(tokio::sync::Semaphore::new(0))),
                ..FakeTransport::default()
            },
        );
        let config = bounded_config(factory);
        let ctx = OperationContext::with_timeout(
            account.id.clone(),
            1,
            std::time::Duration::from_millis(30),
        );

        let started = std::time::Instant::now();
        let result = bounded_operation(
            &ctx,
            backfill_older(&config, &store, &account, &folder, None),
        )
        .await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "a stalled backfill must be bounded by the operation deadline"
        );
        assert!(result.is_err());
    }

    /// A stalled provider submission must not hold the account gate past the
    /// operation deadline; the queued row stays durable.
    #[tokio::test]
    async fn stalled_outbox_flush_is_bounded() {
        use crate::mail::Address;
        use crate::providers::fake::{FakeProviderFactory, FakeProviderSession};
        use crate::send::{OutgoingMessage, queue_submission};

        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(dir.path().join("pige.db")).expect("store");
        store.migrate().expect("migrate");
        let account = bounded_account();
        store.upsert_account(&account).expect("seed account");
        queue_submission(
            &store,
            OutgoingMessage {
                account_id: account.id.clone(),
                to: vec![Address::new(None, "to@example.com")],
                ..OutgoingMessage::default()
            },
            Vec::new(),
        )
        .expect("queue");

        let factory = FakeProviderFactory::new()
            .session(FakeProviderSession::new().delay(std::time::Duration::from_secs(5)));
        let open_ctx = OperationContext::with_timeout(
            account.id.clone(),
            1,
            std::time::Duration::from_secs(30),
        );
        let mut session = factory.open(&account, &open_ctx).await.expect("open");
        let service = session.submission_service().expect("submission");
        let ctx = OperationContext::with_timeout(
            account.id.clone(),
            1,
            std::time::Duration::from_millis(50),
        );

        let started = std::time::Instant::now();
        let result = bounded_flush(&store, &account, service.as_mut(), &ctx).await;
        assert!(result.is_err(), "a stalled flush must fail");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "a stalled flush must be bounded by the operation deadline"
        );
    }
}

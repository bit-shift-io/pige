//! Cloneable view models. Snapshots contain only what the current view needs,
//! with ordering and unread rollups already resolved by the core.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use super::{SNAPSHOT_REVISION, now_unix};
use crate::account::AccountId;
use crate::html::MailDocument;
use crate::mail::{AttachmentPart, Flags, FolderId, FolderKind, MessageId, ThreadId};
use crate::providers::{
    ContactSourceId, DeliveryClass, DeliveryClassification, ProviderCapabilities,
};
use crate::search::{SearchHit, SearchScope};
use crate::send::OutboxEntry;

/// One account row in the navigation rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSummary {
    pub id: AccountId,
    pub label: String,
    pub email: String,
    /// Every unread message cached for this account (all folders).
    pub unread: u32,
    /// Resolved `#rrggbb` accent colour used to tag the account in the UI.
    pub color: String,
    /// Whether the user paused recipient learning for this account. Existing
    /// suggestions remain visible while paused.
    pub learning_paused: bool,
    /// Durable progress for this account's configured contact sources.
    pub contact_sources: Vec<ContactSyncSummary>,
    /// The provider id that owns this account (`imap-smtp`, `gmail`, ...).
    pub provider: String,
    /// Whether this build's registry can open the provider. An unavailable
    /// account is still listed and readable; it is never treated as corrupt.
    pub available: bool,
    /// A user-facing explanation when `available` is false.
    pub unavailable_reason: Option<String>,
}

/// Read-only contact-source progress for settings and account rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContactSyncSummary {
    pub source: ContactSourceId,
    pub enabled: bool,
    /// Contact records observed in the current/last full snapshot. This resets
    /// when a new snapshot generation starts, so it is not a cache size.
    pub scanned: u64,
    /// Distinct remote contacts currently cached for this source.
    pub cached: u64,
    pub complete: bool,
}

/// One account's expandable folder group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSection {
    pub account_id: AccountId,
    pub label: String,
    pub email: String,
    /// Sum of the section's folder unread counts.
    pub unread: u32,
    /// Provider-neutral capabilities observed during the last sync; the UI uses
    /// these to decide which mutation actions to offer. Never a protocol
    /// capability set.
    pub capabilities: ProviderCapabilities,
    pub folders: Vec<FolderSummary>,
}

/// A folder row inside an account section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSummary {
    pub id: FolderId,
    pub name: String,
    pub kind: FolderKind,
    pub unread: u32,
    /// Shown above the account's folded "More" group: Inbox and the recently
    /// opened folders (see [`crate::mail::recent_folders`]).
    pub recent: bool,
}

/// One conversation row in the message list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationSummary {
    pub thread_id: ThreadId,
    pub account_id: AccountId,
    pub subject: String,
    pub sender: String,
    pub snippet: String,
    pub date: i64,
    pub unread: bool,
    pub message_count: u32,
    pub has_attachments: bool,
}

/// The reader pane for one conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationDetail {
    pub thread_id: ThreadId,
    /// The account the conversation belongs to, so the reader can resolve the
    /// current account's folders even in the merged inbox.
    pub account_id: AccountId,
    pub subject: String,
    pub messages: Vec<MessageSummary>,
}

/// The body of a message, or why it is unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageBody {
    /// A body fetch is in flight for this message.
    Loading,
    /// The parsed document, ready to render.
    /// Shared: snapshots are cloned on every change, and a long document must
    /// not be deep-copied each time.
    Document(std::sync::Arc<MailDocument>),
    /// The raw message exceeds the fetch cap and was not downloaded.
    TooLarge,
    /// The body could not be fetched or decrypted. The string is the
    /// provider's already-redacted reason, shown so the failure is not mistaken
    /// for an empty message.
    Failed(String),
}

/// One message inside a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageSummary {
    pub id: MessageId,
    pub sender: String,
    /// The sender's bare email address, for actions that must name the sender
    /// (blocking). Empty when the header carried no from address.
    pub sender_email: String,
    pub to: String,
    pub date: i64,
    pub snippet: String,
    pub flags: Flags,
    pub has_attachments: bool,
    /// Metadata for the newest message's user-visible attachments, in MIME
    /// order. Earlier messages carry an empty list until their bodies load.
    pub attachments: Vec<AttachmentPart>,
    /// The body for the newest message; earlier messages carry `None` so a
    /// conversation's ASTs are not duplicated across every row.
    pub body: Option<MessageBody>,
    /// Normalized provider signature trust verdict. IMAP reports
    /// `NotApplicable`; Proton distinguishes verified, unsigned, unverified,
    /// invalid and unsupported signatures. The reader renders this state; a
    /// decrypted body is never implied to be verified.
    pub signature: crate::providers::SignatureStatus,
}

/// Compose's recipient-level delivery preview. The provider resolves this
/// before sending so the UI can say whether each copy is encrypted or ordinary
/// external mail. A blocked policy returns an error instead of a preview.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeliveryPreview {
    pub recipients: Vec<DeliveryClassification>,
}

impl DeliveryPreview {
    /// Whether every resolved recipient receives an encrypted copy. An empty
    /// preview (providers without a policy) is not an encryption claim.
    pub fn all_encrypted(&self) -> bool {
        !self.recipients.is_empty()
            && self
                .recipients
                .iter()
                .all(|recipient| recipient.class.is_encrypted())
    }

    /// Recipient addresses whose copy is ordinary external mail.
    pub fn ordinary_external(&self) -> Vec<&crate::mail::Address> {
        self.recipients
            .iter()
            .filter(|recipient| recipient.class == DeliveryClass::ExternalOrdinary)
            .map(|recipient| &recipient.address)
            .collect()
    }
}

/// Background sync state exposed to the UI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SyncStatus {
    #[default]
    Idle,
    Syncing,
    Error(String),
}

/// Everything the UI needs to render the current view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelSnapshot {
    /// Process-wide snapshot order; shells discard delayed older deliveries.
    pub revision: u64,
    pub accounts: Vec<AccountSummary>,
    pub sections: Vec<AccountSection>,
    /// Provider ids this build registered. The add-account UI offers native
    /// Google only when `gmail` is present.
    pub available_providers: Vec<String>,
    /// Unread across every account's Inbox folders; rendered above sections.
    pub unified_inbox_unread: u32,
    /// Whether the unified inbox, rather than one folder, is selected.
    pub unified_selected: bool,
    pub selected_folder: Option<FolderId>,
    pub conversations: Vec<ConversationSummary>,
    pub selected_conversation: Option<ConversationDetail>,
    /// The most recent query and scope sent through [`crate::api::search_mail`].
    pub search_query: String,
    pub search_scope: SearchScope,
    /// One hit per matching conversation, newest first.
    pub search_results: Vec<SearchHit>,
    pub status: SyncStatus,
    /// Whether more cached conversations exist below the current page.
    pub has_more: bool,
    /// Locally saved drafts, newest first, for the Drafts folder.
    pub drafts: Vec<OutboxEntry>,
}

// Building the snapshot from the live state.
impl super::AppState {
    /// Read the current view from the store. The store returns everything in one
    /// read transaction so a concurrent sync cannot interleave sections,
    /// folders, and conversations. Store errors degrade to an empty view rather
    /// than failing a UI refresh.
    pub(super) fn build_snapshot(&self) -> ModelSnapshot {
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

        let drafts = self.store.outbox_draft_rows().unwrap_or_default();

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

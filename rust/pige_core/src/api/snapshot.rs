//! Cloneable view models. Snapshots contain only what the current view needs,
//! with ordering and unread rollups already resolved by the core.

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

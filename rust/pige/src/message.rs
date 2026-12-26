//! Messages the shell and its screens exchange.
//!
//! `update` maps these to plain state changes or to API tasks; screens only
//! describe what happened, never how to reach the network.

use iced::Size;
use pige_core::account::presets::ProviderPreset;
use pige_core::account::{Account, AccountId, Security};
use pige_core::api::{ConfigOutcome, ModelSnapshot, RecipientSuggestion};
use pige_core::auth::AuthProgress;
use pige_core::mail::{FolderId, MessageId, ThreadId};
use pige_core::search::{SearchHit, SearchScope};
use pige_core::send::OutboxId;
use pige_core::settings::{HtmlEngine, ListStyle, Settings, ThemeMode};

use crate::screens::accounts::{AccountField, AccountMethod};
use crate::screens::advanced::Row as AdvancedRow;
use crate::screens::compose::{ComposeField, ComposeSeed, RecipientRequestKey};

/// The successful result of saving an account. `warning` carries the
/// session-only credential notice; it is shown in the
/// shell toast after the account screen closes.
#[derive(Debug, Clone)]
pub struct AccountSaveResult {
    pub snapshot: ModelSnapshot,
    pub warning: Option<String>,
    pub account_id: AccountId,
}

/// A password in flight through the update loop. Its `Debug` implementation
/// never prints the secret, so logging a message cannot leak it.
#[derive(Clone, PartialEq, Eq)]
pub struct Password(String);

impl Password {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl std::fmt::Debug for Password {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Password(<redacted>)")
    }
}

#[derive(Debug, Clone)]
// A snapshot is deliberately passed by value: it is the authoritative view
// model, and boxing it would only move the allocation to every match arm.
#[allow(clippy::large_enum_variant)]
pub enum Message {
    /// A fresh view of the cache.
    Snapshot(ModelSnapshot),
    Resized(Size),
    /// Android status/navigation bar and soft-keyboard insets. Desktop never
    /// emits this; the app pads its root by them so content stays inside the
    /// system bars.
    Insets(iced_android::Insets),
    /// The periodic UI tick that keeps relative dates fresh.
    Tick,
    /// A scrollable reported its new vertical offset. The shell shows
    /// scrollbars briefly after a real offset change.
    Scrolled(f32),
    /// The scrollbar idle timer fired; hide the bars once the pause is long.
    ScrollTick,
    /// The inbox list reported its new vertical offset; the app bar follows.
    ListScrolled(f32),
    /// The open conversation reported its new vertical offset.
    ReaderScrolled(f32),
    /// A frame of the app bar sliding back in.
    BarTick,
    ToggleDrawer,
    CloseDrawer,
    /// The pinned unified-inbox shortcut.
    SelectAllInboxes,
    SelectFolder(FolderId),
    /// Expand or collapse one account's folder group.
    ToggleAccount(AccountId),
    /// Fold or unfold an account's less-used folders.
    ToggleMoreFolders(AccountId),
    LoadOlder,
    SyncNow,
    /// The desktop's periodic sync interval elapsed.
    AutoSync,
    /// A periodic sync finished. Failures are not toasted every interval; the
    /// snapshot's status already reports them.
    AutoSynced(Result<ModelSnapshot, String>),
    /// A user-facing sync finished; successful syncs schedule quiet prefetch.
    Synced(Result<ModelSnapshot, String>),
    AccountSynced(AccountId, Result<ModelSnapshot, String>),
    /// Pull-to-refresh from the list.
    Refresh,
    /// Reveal the search field under the app bar.
    OpenSearch,
    /// Hide search and clear its query and results.
    CloseSearch,
    /// The search field changed.
    SearchChanged(String),
    /// The user cycled the search scope chip.
    SearchScopeChanged(SearchScope),
    /// A background search finished. The query is echoed so a slow response
    /// for an older keystroke cannot replace newer results.
    SearchResults {
        query: String,
        scope: SearchScope,
        result: Result<Vec<SearchHit>, String>,
    },
    /// A conversation was chosen; the reader lands in a later task.
    OpenConversation(ThreadId),
    /// The reader's earlier-message section was toggled.
    ToggleEarlier,
    /// The reader toolbar: return to the list (deselect the conversation).
    ConversationBack,
    /// The Android Back button/gesture. Closes the innermost surface.
    Back,
    /// The reader toolbar: archive the open conversation.
    ArchiveConversation,
    /// The reader toolbar: move the open conversation to Trash.
    TrashConversation,
    /// The reader toolbar: mark the open conversation unread.
    MarkUnread,
    /// The reader toolbar: open the "Move to folder" picker.
    OpenMovePicker,
    /// The reader toolbar: dismiss the "Move to folder" picker.
    CloseMovePicker,
    /// The reader app-bar overflow menu was opened.
    OpenReaderMenu,
    /// The reader app-bar overflow menu was dismissed.
    CloseReaderMenu,
    /// Move the open conversation to the account's spam folder.
    ReportSpam,
    /// Remember the open conversation's sender as blocked, and file it as spam.
    BlockSender,
    /// Printing is not built yet; the menu item reports that.
    PrintConversation,
    /// The reader toolbar: move the conversation to a chosen folder.
    MoveConversation(FolderId),
    /// The reader toolbar: open the permanent-delete confirmation dialog.
    OpenDeleteConfirm,
    /// The reader toolbar: cancel the permanent-delete confirmation.
    CancelDeleteConfirm,
    /// The reader toolbar: confirm the permanent delete.
    ConfirmDelete,
    /// Open a link from a message body.
    OpenUrl(String),
    /// Download (if needed) and open one attachment from the reader.
    OpenAttachment(MessageId, String),
    /// A reader chip's "Save…" action: open the native save dialog prefilled
    /// with the attachment's hardened filename. Android also needs the part's
    /// MIME type to prefill the SAF create-document intent.
    SaveAttachmentAs {
        message: MessageId,
        part: String,
        filename: String,
        content_type: String,
    },
    /// The native save dialog returned. `None` means the user cancelled.
    SaveAttachmentChosen {
        message: MessageId,
        part: String,
        destination: Option<std::path::PathBuf>,
    },
    /// One attachment was written (or failed) at the chosen destination.
    AttachmentSaved(Result<std::path::PathBuf, String>),
    /// Show a received picture in a dialog.
    PreviewAttachment {
        message: MessageId,
        part: String,
        filename: String,
    },
    /// The previewed picture's file is ready (or could not be fetched).
    AttachmentPreviewReady(Result<crate::app::AttachmentPreview, String>),
    CloseAttachmentPreview,
    /// The reader's "Save all": open the native folder picker.
    SaveAllAttachments(MessageId),
    /// The Save all folder picker returned. `None` means the user cancelled.
    SaveAllFolderChosen {
        message: MessageId,
        directory: Option<std::path::PathBuf>,
    },
    /// The Save all batch finished, with the files it wrote.
    AttachmentsSaved(Result<Vec<std::path::PathBuf>, String>),
    /// The Android SAF document/tree picker returned for a pending save.
    /// `None` means the user cancelled; the request id pairs the result with
    /// the dialog that asked for it.
    AttachmentDestinationPicked {
        request: String,
        uri: Option<String>,
    },
    /// One attachment was delivered to its picked SAF target (or failed).
    /// The name is the hardened filename the dialog was prefilled with.
    AttachmentSavedToUri(Result<String, String>),
    /// The Save all batch finished in the picked SAF tree (or failed), with
    /// the number of documents written.
    AttachmentsSavedToTree(Result<usize, String>),
    Compose,
    /// Start a reply, reply-all or forward from the open conversation.
    Reply,
    ReplyAll,
    Forward,
    /// Mark every unread message in the current folder (or every Inbox in the
    /// merged view) read.
    MarkAllRead,
    /// A reply/forward prefill or a saved draft arrived from the API. The
    /// origin names the pane that asked for it, so closing the composer
    /// returns there.
    ComposeLoaded(crate::app::ComposeOrigin, Result<ComposeSeed, String>),
    /// A draft row was chosen from the Drafts folder.
    OpenDraft(OutboxId),
    ComposeField(ComposeField, String),
    /// The caret moved inside a recipient field, as a UTF-8 byte offset.
    ComposeCaret(ComposeField, usize),
    /// A debounced recipient lookup may run now.
    RecipientQueryReady(RecipientRequestKey),
    /// Local results arrived; the key rejects responses for an old request.
    RecipientSuggestionsLoaded {
        key: RecipientRequestKey,
        result: Result<Vec<RecipientSuggestion>, String>,
    },
    /// The user explicitly accepted one row (keyboard or touch). `None` means
    /// "whatever row is highlighted now" (keyboard Enter), so a batched
    /// ArrowDown cannot leave a stale view-time index behind.
    RecipientSuggestionChosen {
        key: RecipientRequestKey,
        index: Option<usize>,
    },
    /// Arrow keys moved the highlighted row.
    RecipientSuggestionMoved {
        key: RecipientRequestKey,
        index: usize,
    },
    /// Escape/Back hid the list without inserting anything.
    RecipientSuggestionDismissed(RecipientRequestKey),
    ComposeBody(iced::widget::text_editor::Action),
    ComposeSend,
    /// Open the file picker to attach files to the open composer.
    ComposeAttach,
    /// Files chosen in the picker or dropped on the window.
    ComposeFilesPicked(Vec<std::path::PathBuf>),
    /// The picked files, read (or refused) one by one.
    ComposeAttachmentsRead(Vec<Result<pige_core::providers::SubmissionAttachment, String>>),
    ComposeRemoveAttachment(String),
    ComposeSent(Result<pige_core::api::SendOutcome, String>),
    ComposeSaveDraft,
    ComposeSaved(Result<OutboxId, String>),
    ComposeDiscard,
    ComposeDiscarded(Result<ModelSnapshot, String>),
    ComposeClose,
    /// The docked composer's collapse/expand chevron. Only meaningful while
    /// the composer is docked under the reader; the draft itself is untouched.
    ComposeCollapseToggled,
    /// Reveal the Cc and Bcc lines in the composer.
    ComposeShowCcBcc,
    /// The split divider was pressed: a drag is active until Released.
    ComposeDividerGrabbed,
    /// The drag overlay reported a cursor y (reader-column coordinates).
    ComposeDividerDragged {
        y: f32,
    },
    /// The split divider drag ended.
    ComposeDividerReleased,
    /// The compose header's Back affordance: close the surface and return to
    /// the pane it was opened from (the reader for reply/forward, the list for
    /// new mail and drafts). Routes through the same close path, so a
    /// non-empty form still auto-saves.
    ComposeBack,
    /// The full-window settings screen was requested.
    Settings,
    /// Close the settings screen and return to mail.
    CloseSettings,
    /// Open the Advanced screen from Settings.
    OpenAdvanced,
    /// Close the Advanced screen and return to Settings.
    CloseAdvanced,
    /// An Advanced-screen action row was pressed.
    Advanced(AdvancedRow),
    /// A backup finished; the name is the file written.
    BackupDone(Result<String, String>),
    /// The backup list arrived.
    BackupsListed(Result<Vec<String>, String>),
    /// Whether the app may read backups from a previous install (Android).
    RestoreAccessChecked(bool),
    /// The system "All files access" screen was opened.
    RestoreAccessRequested(Result<(), String>),
    /// A backup was chosen from the restore picker; ask to confirm.
    RestoreChosen(String),
    /// The restore was confirmed and should run.
    RestoreConfirmed,
    /// The restore picker or its confirmation was dismissed.
    RestoreCancelled,
    /// A restore finished, with the file name it used.
    RestoreDone(String, Result<ConfigOutcome, String>),
    /// The factory-reset confirmation was accepted.
    ResetConfirmed,
    /// The factory-reset confirmation was dismissed.
    ResetCancelled,
    /// A factory reset finished.
    ResetDone(Result<ConfigOutcome, String>),
    /// Persisted settings arrived from the store (startup and screen open).
    SettingsLoaded(Settings),
    /// The sync-interval field changed. Kept as text until save so partial
    /// input is not clamped mid-keystroke.
    SettingsSyncChanged(String),
    /// The notifications toggle changed.
    SettingsNotificationsToggled(bool),
    /// The background-sync toggle changed.
    SettingsBackgroundSyncToggled(bool),
    SettingsPrefetchToggled(bool),
    /// The theme choice changed.
    SettingsThemeChanged(ThemeMode),
    /// The message list presentation changed.
    SettingsListStyleChanged(ListStyle),
    SettingsCollapseBarToggled(bool),
    SettingsHtmlEngineChanged(HtmlEngine),
    /// The window system's device pixels per logical point.
    WindowScale(f32),
    /// A rendered HTML page finished (or failed) for this key.
    HtmlRendered(
        crate::html_render::HtmlKey,
        Result<Option<crate::html_render::HtmlOutcome>, String>,
    ),
    /// A tap on a rendered page, in page (CSS px) coordinates.
    HtmlTap(pige_render::PageId, f32, f32),
    /// Switch one message between the rendered and simplified views.
    HtmlToggleSimplified(MessageId),
    /// Load remote images for one message's rendered view.
    HtmlLoadRemote(MessageId),
    /// The open-delay elapsed for a thread; mark it read if still open.
    MarkOpenedRead(ThreadId),
    /// Download an earlier message's body in the open conversation.
    LoadBody(MessageId),
    /// A key press no widget consumed (desktop shortcuts).
    Shortcut(iced::keyboard::Key, iced::keyboard::Modifiers),
    /// Persist the edited settings and reschedule background sync.
    SettingsSave,
    /// The save finished, off the UI thread.
    SettingsSaved(Result<(), String>),
    /// Pause or resume recipient learning for one account.
    LearningPause(AccountId, bool),
    /// Ask to clear one account's learned recipient suggestions.
    LearningClear(AccountId),
    /// Ask to rebuild one account's learned recipient suggestions.
    LearningRebuild(AccountId),
    /// The clear confirmation was accepted.
    LearningClearConfirmed,
    /// The rebuild confirmation was accepted.
    LearningRebuildConfirmed,
    /// The clear/rebuild confirmation was dismissed.
    LearningActionCancelled,
    /// A learning action finished, with the toast copy to show.
    LearningActionDone(String, Result<(), String>),
    /// The operating system reported its light/dark preference.
    SystemTheme(iced::theme::Mode),
    /// The Android system font scale changed.
    SystemScale(f32),
    /// The account screen is open.
    OpenAccounts,
    CloseAccounts,
    AccountNew,
    AccountEdit(AccountId),
    AccountLoaded(Result<Account, String>),
    AccountCancel,
    AccountFieldChanged(AccountField, String),
    AccountMethodChanged(AccountMethod),
    AccountGoogleContactsToggled(bool),
    /// Start (or reconnect) native Google sign-in. `switch_backend` is the
    /// explicit IMAP-to-Gmail conversion and is gated by `can_switch_backend`;
    /// `enable_contacts` requests the optional People scopes.
    GoogleAuth {
        account: Option<AccountId>,
        enable_contacts: bool,
        switch_backend: bool,
    },
    /// Enable or disable the two Google People sources for an existing account.
    GoogleContactsToggle(AccountId, bool),
    /// A Google sign-in finished. `Ok(None)` means the user cancelled.
    GoogleAuthFinished(Result<Option<ModelSnapshot>, String>),
    /// Start (or resume) the native Proton interactive flow.
    ProtonAuth {
        account: Option<AccountId>,
        email: String,
        enable_contacts: bool,
        resume: bool,
    },
    /// One challenge step from the Proton adapter.
    ProtonAuthProgress(Result<AuthProgress, String>),
    /// Redacted password/code/token input for the current Proton challenge.
    ProtonAnswerChanged(Password),
    ProtonAuthSubmit,
    /// A Proton sign-in finished. `Ok(None)` means it was cancelled.
    ProtonAuthFinished(Result<Option<ModelSnapshot>, String>),
    ProtonContactsToggled(bool),
    ProtonContactsToggle(AccountId, bool),
    /// A debounced delivery classification for the open compose form.
    ComposeDeliveryChecked {
        generation: u64,
        result: Result<pige_core::api::DeliveryPreview, pige_core::api::DeliveryPreviewError>,
    },
    /// Show or hide the typed password on the account form.
    TogglePasswordVisible,
    AccountPasswordChanged(Password),
    AccountPresetChanged(ProviderPreset),
    AccountImapSecurityChanged(Security),
    AccountSmtpSecurityChanged(Security),
    AccountTest,
    AccountTested(Result<(), String>),
    AccountSave,
    AccountSaved(Result<AccountSaveResult, String>),
    AccountRemove(AccountId),
    AccountRemoveConfirmed(AccountId),
    AccountRemoveCancelled,
    AccountRemoved(Result<ModelSnapshot, String>),
    AccountLabelDraft(AccountId, String),
    AccountLabelCommit(AccountId),
    AccountLabelRenamed(Result<ModelSnapshot, String>),
    /// Choose a new accent colour for an account.
    SetAccountColor(AccountId, String),
    AccountColorSet(Result<ModelSnapshot, String>),
    Error(String),
    /// A brief result message for the shared toast.
    Toast(String),
    /// The 4-second expiry for the toast with this generation; a stale value
    /// must not dismiss a newer message.
    ToastExpired(u64),
    Noop,
}

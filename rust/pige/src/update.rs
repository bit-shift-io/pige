//! The Elm update loop: turn messages into state changes and API tasks.

use std::future::Future;
use std::time::Duration;

use iced::window;
use iced::{Subscription, Task};
use pige_core::account::AccountId;
use pige_core::api::{self, AccountInput, ConfigOutcome, ModelSnapshot};
use pige_core::auth::{AuthAnswer, AuthChallenge, AuthProgress, AuthRequest};
use pige_core::mail::{AttachmentPart, FolderId, FolderKind, MessageId, ThreadId};
use pige_core::platform::credentials_unavailable;
use pige_core::providers::{
    AuthAttemptId, ContactSourceId, GMAIL_PROVIDER, PROTON_PROVIDER, ProviderId,
};
use pige_core::settings::{Settings, ThemeMode};
use tokio::sync::broadcast::error::RecvError;

use crate::app::{App, COMPOSER_MIN_HEIGHT, ComposeOrigin, LearningConfirm, READER_MIN_HEIGHT};
use crate::layout::Breakpoint;
use crate::message::{AccountSaveResult, Message};
use crate::screens::accounts::{AccountField, TestState};
use crate::screens::compose::{ComposeSeed, ComposeState};

impl App {
    /// Show `message` in the shared toast and schedule its expiry. A newer
    /// toast supersedes an older one; the generation guard keeps an older
    /// expiry from clearing a newer message.
    pub(crate) fn show_toast(&mut self, message: String) -> Task<Message> {
        let generation = self.toast.show(message);
        Task::perform(
            async move {
                tokio::time::sleep(Duration::from_secs(4)).await;
                generation
            },
            Message::ToastExpired,
        )
    }

    /// Apply a restore or reset: refresh the snapshot, adopt the new settings
    /// (theme and background sync), and keep the edited interval text in step.
    fn apply_config_outcome(&mut self, outcome: ConfigOutcome) {
        self.apply_snapshot(outcome.snapshot);
        self.settings = outcome.settings;
        self.settings_sync = self.settings.sync_minutes.to_string();
        match self.settings.theme {
            ThemeMode::Light => self.set_dark(false),
            ThemeMode::Dark => self.set_dark(true),
            ThemeMode::System => {}
        }
        crate::platform::apply_background_sync(
            self.settings.background_sync,
            self.settings.sync_minutes,
        );
    }

    pub(crate) fn update(&mut self, message: Message) -> Task<Message> {
        let task = self.update_inner(message);
        // Any change (selection, body arrival, resize, settings) may call
        // for a different rendered HTML page.
        let render = self.ensure_html_render();
        Task::batch([task, render])
    }

    fn update_inner(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Snapshot(snapshot) => self.apply_snapshot(snapshot),
            Message::Resized(size) => {
                self.size = size;
                if Breakpoint::from_width(size.width) == Breakpoint::Expanded {
                    self.drawer_open = false;
                }
            }
            Message::Insets(insets) => self.insets = insets,
            Message::SystemScale(scale) => self.apply_system_scale(scale),
            Message::Spin => self.spin_phase = self.spin_phase.wrapping_add(1),
            Message::Tick => {
                // Keep SQLite work off the UI thread; the executor produces a
                // snapshot and delivers it as a normal message.
                return Task::perform(async { api::snapshot() }, Message::Snapshot);
            }
            Message::Scrolled(offset) => {
                // Layout-only notifications repeat the last offset; only a real
                // change counts as scrolling and reveals the scrollbars.
                if (offset - self.scroll_offset).abs() > f32::EPSILON {
                    self.scroll_offset = offset;
                    self.scroll_last = Some(std::time::Instant::now());
                }
            }
            Message::ListScrolled(offset) => {
                let _ = self.update(Message::Scrolled(offset));
                follow_scroll(&mut self.list_bar, self.settings.collapse_app_bar, offset);
            }
            Message::ReaderScrolled(offset) => {
                let _ = self.update(Message::Scrolled(offset));
                follow_scroll(&mut self.reader_bar, self.settings.collapse_app_bar, offset);
            }
            Message::BarTick => {
                let now = std::time::Instant::now();
                self.list_bar.tick(now);
                self.reader_bar.tick(now);
            }
            Message::ScrollTick => {
                if self
                    .scroll_last
                    .is_some_and(|last| last.elapsed() >= crate::app::SCROLLBAR_IDLE)
                {
                    self.scroll_last = None;
                }
            }
            Message::ToggleDrawer => self.drawer_open = true,
            Message::CloseDrawer => self.drawer_open = false,
            Message::SelectAllInboxes => {
                self.drawer_open = false;
                return snapshot_task(api::select_unified());
            }
            Message::SelectFolder(folder) => {
                // Picking a folder folds "More" again; the folder itself now
                // counts as recent and stays listed above it.
                self.more_open.clear();
                return self.select_folder(folder);
            }
            Message::ToggleAccount(account) => {
                if !self.collapsed.remove(&account) {
                    self.collapsed.insert(account);
                }
            }
            Message::ToggleMoreFolders(account) => {
                if !self.more_open.remove(&account) {
                    self.more_open.insert(account);
                }
            }
            Message::LoadOlder => {
                if self.snapshot.unified_selected {
                    return snapshot_task(api::load_older_unified());
                }
                if let Some(folder) = self.snapshot.selected_folder.clone() {
                    return snapshot_task(async move { api::load_older(&folder).await });
                }
            }
            Message::SyncNow | Message::Refresh => {
                return synced_with_prefetch(api::sync_all());
            }
            Message::AutoSync => {
                if !self.syncing() {
                    return Task::perform(api::sync_all(), Message::AutoSynced);
                }
            }
            Message::AutoSynced(result) => {
                if let Ok(snapshot) = result {
                    self.apply_snapshot(snapshot);
                    return prefetch_task();
                }
            }
            Message::Synced(result) => match result {
                Ok(snapshot) => {
                    self.apply_snapshot(snapshot);
                    return prefetch_task();
                }
                Err(error) => return self.show_toast(error),
            },
            Message::OpenSearch => self.search_open = true,
            Message::CloseSearch => {
                self.search_open = false;
                self.search.clear();
                self.search_results.clear();
            }
            Message::SearchChanged(query) => {
                self.search = query;
                return self.run_search();
            }
            Message::SearchScopeChanged(scope) => {
                self.search_scope = scope;
                return self.run_search();
            }
            Message::SearchResults {
                query,
                scope,
                result,
            } => {
                if query == self.search && scope == self.search_scope {
                    match result {
                        Ok(hits) => self.search_results = hits,
                        Err(error) => return self.show_toast(error),
                    }
                }
            }
            Message::OpenConversation(thread_id) => {
                self.drawer_open = false;
                self.reader_bar.reset();
                let open_thread = thread_id.clone();
                let open = Task::perform(
                    async move { api::open_conversation(&open_thread).await },
                    |result| match result {
                        Ok(snapshot) => Message::Snapshot(snapshot),
                        Err(error) => Message::Error(error),
                    },
                );
                // Mark read through the server-backed, current-folder-scoped
                // path. The automatic open path stays silent when offline: a
                // failed STORE must not raise a snackbar the user did not ask
                // for, and the next sync reconciles flags from the server.
                // The delay lets a quick skim through the list leave mail
                // unread: `MarkOpenedRead` only applies if the thread is
                // still the one open when it fires.
                let mark_thread = thread_id.clone();
                let mark_read = Task::perform(
                    async move {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        mark_thread
                    },
                    Message::MarkOpenedRead,
                );
                return Task::batch([open, mark_read]);
            }
            Message::Shortcut(key, modifiers) => return self.shortcut(key, modifiers),
            Message::LoadBody(message) => {
                return snapshot_task(async move { api::load_message_body(&message).await });
            }
            Message::MarkOpenedRead(thread_id) => {
                let still_open = self
                    .snapshot
                    .selected_conversation
                    .as_ref()
                    .is_some_and(|detail| detail.thread_id == thread_id);
                if still_open {
                    return Task::perform(
                        async move { api::set_read(&thread_id, true).await },
                        |result| match result {
                            Ok(snapshot) => Message::Snapshot(snapshot),
                            Err(_) => Message::Noop,
                        },
                    );
                }
            }
            Message::ToggleEarlier => self.reader_expanded = !self.reader_expanded,
            Message::ConversationBack => return self.reader_back(),
            Message::Back => {
                if self.reader_menu_open {
                    self.reader_menu_open = false;
                } else if self.delete_confirm_open {
                    self.delete_confirm_open = false;
                } else if self.move_picker_open {
                    self.move_picker_open = false;
                } else if let Some(key) = self
                    .compose
                    .as_ref()
                    .and_then(ComposeState::active_suggestion_key)
                    .cloned()
                {
                    return Task::done(Message::RecipientSuggestionDismissed(key));
                } else if self.compose.is_some() {
                    return self.close_compose();
                } else if self.accounts_open {
                    self.accounts_open = false;
                    self.accounts.close_form();
                    self.accounts.confirm_remove = None;
                } else if self.advanced_open {
                    self.advanced_open = false;
                } else if self.learning_confirm.is_some() {
                    self.learning_confirm = None;
                } else if self.settings_open {
                    self.settings_open = false;
                } else if self.drawer_open {
                    self.drawer_open = false;
                } else if self.snapshot.selected_conversation.is_some() {
                    return self.reader_back();
                } else if self.search_open {
                    self.search_open = false;
                    self.search.clear();
                    self.search_results.clear();
                }
            }
            Message::ArchiveConversation => {
                self.reader_menu_open = false;
                if let Some(thread) = self.open_thread() {
                    return snapshot_task(async move { api::archive_thread(&thread).await });
                }
            }
            Message::TrashConversation => {
                self.reader_menu_open = false;
                if let Some(thread) = self.open_thread() {
                    return snapshot_task(async move { api::trash_thread(&thread).await });
                }
            }
            Message::MarkUnread => {
                self.reader_menu_open = false;
                if let Some(thread) = self.open_thread() {
                    return snapshot_task(async move { api::set_read(&thread, false).await });
                }
            }
            Message::OpenMovePicker => {
                self.reader_menu_open = false;
                self.move_picker_open = true;
            }
            Message::CloseMovePicker => self.move_picker_open = false,
            Message::MoveConversation(folder) => {
                self.move_picker_open = false;
                self.reader_menu_open = false;
                if let Some(thread) = self.open_thread() {
                    return snapshot_task(async move { api::move_thread(&thread, &folder).await });
                }
            }
            Message::OpenReaderMenu => self.reader_menu_open = true,
            Message::CloseReaderMenu => self.reader_menu_open = false,
            Message::ReportSpam => {
                self.reader_menu_open = false;
                let Some(detail) = self.snapshot.selected_conversation.as_ref() else {
                    return Task::none();
                };
                let thread = detail.thread_id.clone();
                let Some(junk) = self.junk_folder(&detail.account_id) else {
                    return self.show_toast("This account has no spam folder.".to_string());
                };
                return snapshot_task(async move { api::move_thread(&thread, &junk).await });
            }
            Message::BlockSender => {
                self.reader_menu_open = false;
                let Some(detail) = self.snapshot.selected_conversation.as_ref() else {
                    return Task::none();
                };
                let thread = detail.thread_id.clone();
                let address = detail
                    .messages
                    .first()
                    .map(|message| message.sender_email.clone())
                    .unwrap_or_default();
                if address.trim().is_empty() {
                    return self
                        .show_toast("This message has no sender address to block.".to_string());
                }
                let junk = self.junk_folder(&detail.account_id);
                let confirmation = Task::done(Message::Toast(format!("Blocked {address}.")));
                let action = Task::perform(
                    async move {
                        api::block_sender(&address)?;
                        if let Some(junk) = junk {
                            api::move_thread(&thread, &junk).await?;
                        }
                        Ok(api::snapshot())
                    },
                    |result| match result {
                        Ok(snapshot) => Message::Snapshot(snapshot),
                        Err(error) => Message::Error(error),
                    },
                );
                return Task::batch([action, confirmation]);
            }
            Message::PrintConversation => {
                self.reader_menu_open = false;
                return self.show_toast("Printing isn't supported yet.".to_string());
            }
            Message::OpenDeleteConfirm => self.delete_confirm_open = true,
            Message::CancelDeleteConfirm => self.delete_confirm_open = false,
            Message::ConfirmDelete => {
                self.delete_confirm_open = false;
                if let Some(thread) = self.open_thread() {
                    return snapshot_task(
                        async move { api::delete_permanently(&thread, true).await },
                    );
                }
            }
            Message::OpenUrl(url) => {
                // mailto links compose in pige rather than another mail app.
                let account = self
                    .snapshot
                    .selected_conversation
                    .as_ref()
                    .map(|detail| detail.account_id.clone())
                    .or_else(|| self.selected_account.clone())
                    .or_else(|| self.snapshot.accounts.first().map(|a| a.id.clone()));
                if let Some(account) = account
                    && let Some(message) = pige_core::send::mailto_message(&account, &url)
                {
                    let origin = if self.snapshot.selected_conversation.is_some() {
                        ComposeOrigin::Reader
                    } else {
                        ComposeOrigin::List
                    };
                    return Task::done(Message::ComposeLoaded(
                        origin,
                        Ok(ComposeSeed { id: None, message }),
                    ));
                }
                if let Err(error) = api::open_url(&url) {
                    return self.show_toast(error);
                }
            }
            Message::OpenAttachment(message, part) => {
                return Task::perform(
                    async move { api::open_attachment(&message, &part).await },
                    |result| match result {
                        Ok(_) => Message::Noop,
                        Err(error) => Message::Error(error),
                    },
                );
            }
            Message::SaveAttachmentAs {
                message,
                part,
                filename,
                content_type,
            } => return save_attachment_dialog(message, part, filename, content_type),
            Message::SaveAttachmentChosen {
                message,
                part,
                destination,
            } => {
                if let Some(destination) = destination {
                    return Task::perform(
                        async move { api::save_attachment_to(&message, &part, &destination).await },
                        Message::AttachmentSaved,
                    );
                }
            }
            Message::AttachmentSaved(result) => match result {
                Ok(path) => {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.to_string_lossy().into_owned());
                    return self.show_toast(format!("Saved {name}."));
                }
                Err(error) => return self.show_toast(error),
            },
            Message::SaveAllAttachments => return save_all_folder_dialog(),
            Message::SaveAllFolderChosen(directory) => {
                if let Some(directory) = directory {
                    let Some((message, parts)) = open_message_attachments(&self.snapshot) else {
                        return Task::none();
                    };
                    return Task::perform(
                        async move { api::save_attachments_to(&message, &parts, &directory).await },
                        Message::AttachmentsSaved,
                    );
                }
            }
            Message::AttachmentsSaved(result) => match result {
                Ok(paths) => {
                    let count = paths.len();
                    return self.show_toast(format!(
                        "Saved {count} {}.",
                        if count == 1 { "file" } else { "files" }
                    ));
                }
                Err(error) => return self.show_toast(error),
            },
            Message::AttachmentDestinationPicked { request, uri } => {
                let open = open_message_attachments(&self.snapshot);
                return attachment_save_picked(
                    crate::platform::attachment_picker(),
                    request,
                    uri,
                    open,
                );
            }
            Message::AttachmentSavedToUri(result) => match result {
                Ok(name) => return self.show_toast(format!("Saved {name}.")),
                Err(error) => return self.show_toast(error),
            },
            Message::AttachmentsSavedToTree(result) => match result {
                Ok(count) => {
                    return self.show_toast(format!(
                        "Saved {count} {}.",
                        if count == 1 { "file" } else { "files" }
                    ));
                }
                Err(error) => return self.show_toast(error),
            },
            Message::OpenAccounts => {
                // Accounts opens over Settings, so Back returns there.
                self.drawer_open = false;
                self.accounts_open = true;
                self.accounts.open(&self.snapshot);
                // First run goes straight to the form; afterwards the screen
                // shows the list so labels and removals are one click away.
                if self.snapshot.accounts.is_empty() {
                    let google_available = provider_available(&self.snapshot, GMAIL_PROVIDER);
                    let proton_available = provider_available(&self.snapshot, PROTON_PROVIDER);
                    self.accounts
                        .start_new_with_providers(google_available, proton_available);
                }
            }
            Message::CloseAccounts => {
                self.accounts_open = false;
                self.accounts.close_form();
                self.accounts.confirm_remove = None;
            }
            Message::AccountNew => {
                let google_available = provider_available(&self.snapshot, GMAIL_PROVIDER);
                let proton_available = provider_available(&self.snapshot, PROTON_PROVIDER);
                self.accounts
                    .start_new_with_providers(google_available, proton_available);
            }
            Message::AccountEdit(id) => {
                return Task::perform(async move { api::account(&id) }, Message::AccountLoaded);
            }
            Message::AccountLoaded(result) => match result {
                Ok(account) => self.accounts.edit(&account),
                Err(error) => return self.show_toast(error),
            },
            Message::AccountCancel => {
                let attempt = self
                    .accounts
                    .form
                    .as_ref()
                    .and_then(|form| form.proton_attempt.clone());
                self.accounts.close_form();
                if let Some(attempt) = attempt {
                    return Task::perform(
                        async move {
                            let _ = api::cancel_auth(&attempt).await;
                        },
                        |_| Message::Noop,
                    );
                }
            }
            Message::AccountFieldChanged(field, value) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    let old_email = form.email.clone();
                    form.apply_field(field, value);
                    if field == AccountField::Email
                        && (form.username.is_empty() || form.username == old_email)
                    {
                        form.username = form.email.clone();
                    }
                }
            }
            Message::AccountPasswordChanged(password) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.apply_field(AccountField::Password, password.into_inner());
                }
            }
            Message::AccountMethodChanged(method) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.choose_method(method);
                }
            }
            Message::AccountGoogleContactsToggled(enabled) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.google_contacts = enabled;
                }
            }
            Message::GoogleAuth {
                account,
                enable_contacts,
                switch_backend,
            } => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.busy = true;
                    form.test = TestState::Testing;
                }
                return Task::perform(
                    google_auth(account, enable_contacts, switch_backend),
                    Message::GoogleAuthFinished,
                );
            }
            Message::GoogleContactsToggle(account, enabled) => {
                return Task::perform(
                    set_google_contacts(account, enabled),
                    Message::GoogleAuthFinished,
                );
            }
            Message::GoogleAuthFinished(result) => match result {
                Ok(Some(snapshot)) => {
                    self.apply_snapshot(snapshot);
                    self.accounts.close_form();
                    self.accounts_open = false;
                    return prefetch_task();
                }
                Ok(None) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.test = TestState::Idle;
                    }
                    self.accounts.notice = Some("Google sign-in was cancelled.".to_string());
                }
                Err(error) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.test = TestState::Failed(error.clone());
                    }
                    return self.show_toast(error);
                }
            },
            Message::ProtonAuth {
                account,
                email,
                enable_contacts,
                resume,
            } => {
                // A list-row "Unlock / reconnect" starts from a summary with no
                // form open. Open the Proton pane first so a password/TOTP/
                // mailbox-unlock challenge has a visible prompt and answer
                // field instead of being silently discarded.
                if self.accounts.form.is_none()
                    && let Some(id) = account.as_ref()
                    && let Some(summary) = self
                        .snapshot
                        .accounts
                        .iter()
                        .find(|candidate| &candidate.id == id)
                {
                    self.accounts.start_proton_reconnect(summary);
                }
                self.accounts.proton_contacts_request = enable_contacts;
                if let Some(form) = self.accounts.form.as_mut() {
                    form.busy = true;
                    form.test = TestState::Idle;
                    form.clear_proton_challenge();
                }
                return Task::perform(
                    proton_start(account, email, enable_contacts, resume),
                    Message::ProtonAuthProgress,
                );
            }
            Message::ProtonAuthProgress(result) => match result {
                Ok(AuthProgress::Challenge { attempt, challenge }) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        if let AuthChallenge::Unsupported { reason } = &challenge {
                            form.test = TestState::Failed(reason.clone());
                        }
                        form.set_proton_challenge(attempt, challenge);
                    }
                }
                Ok(AuthProgress::Complete(authenticated)) => {
                    let enable_contacts = self.accounts.proton_contacts_request;
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = true;
                        form.clear_proton_challenge();
                    }
                    return Task::perform(
                        proton_finish(authenticated, enable_contacts),
                        Message::ProtonAuthFinished,
                    );
                }
                Ok(AuthProgress::Cancelled) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.clear_proton_challenge();
                    }
                    self.accounts.notice = Some("Proton sign-in was cancelled.".to_string());
                }
                Err(error) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.test = TestState::Failed(error.clone());
                    }
                    return self.show_toast(error);
                }
            },
            Message::ProtonAnswerChanged(password) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.proton_answer = password.into_inner();
                }
            }
            Message::ProtonAuthSubmit => {
                let Some(form) = self.accounts.form.as_mut() else {
                    return Task::none();
                };
                let (Some(attempt), Some(challenge)) =
                    (form.proton_attempt.clone(), form.proton_challenge.clone())
                else {
                    return Task::none();
                };
                if !form.proton_accepts_answer() {
                    return Task::none();
                }
                let answer = std::mem::take(&mut form.proton_answer);
                form.busy = true;
                form.test = TestState::Idle;
                return Task::perform(
                    proton_answer(attempt, challenge, answer),
                    Message::ProtonAuthProgress,
                );
            }
            Message::ProtonAuthFinished(result) => match result {
                Ok(Some(snapshot)) => {
                    self.apply_snapshot(snapshot);
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.clear_proton_challenge();
                    }
                    self.accounts.close_form();
                    self.accounts_open = false;
                    return prefetch_task();
                }
                Ok(None) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.clear_proton_challenge();
                    }
                    self.accounts.notice = Some("Proton sign-in was cancelled.".to_string());
                }
                Err(error) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.test = TestState::Failed(error.clone());
                    }
                    return self.show_toast(error);
                }
            },
            Message::ProtonContactsToggled(enabled) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.proton_contacts = enabled;
                }
            }
            Message::ProtonContactsToggle(account, enabled) => {
                if enabled {
                    // Enabling contacts is an interactive Proton authorization,
                    // so it needs the same challenge pane as a reconnect.
                    if self.accounts.form.is_none()
                        && let Some(summary) = self
                            .snapshot
                            .accounts
                            .iter()
                            .find(|candidate| candidate.id == account)
                    {
                        self.accounts.start_proton_reconnect(summary);
                    }
                    self.accounts.proton_contacts_request = true;
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = true;
                        form.test = TestState::Idle;
                        form.clear_proton_challenge();
                    }
                    let email = self
                        .snapshot
                        .accounts
                        .iter()
                        .find(|candidate| candidate.id == account)
                        .map(|candidate| candidate.email.clone())
                        .unwrap_or_default();
                    return Task::perform(
                        proton_start(Some(account), email, true, true),
                        Message::ProtonAuthProgress,
                    );
                }
                return Task::perform(
                    async move {
                        api::set_contact_sync(
                            &account,
                            &ContactSourceId::from(pige_core::account::PROTON_CONTACTS_SOURCE_ID),
                            false,
                        )?;
                        Ok(Some(api::snapshot()))
                    },
                    Message::ProtonAuthFinished,
                );
            }
            Message::AccountPresetChanged(preset) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.choose_preset(preset);
                }
            }
            Message::AccountImapSecurityChanged(security) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.imap_security = security;
                    form.test = TestState::Idle;
                }
            }
            Message::AccountSmtpSecurityChanged(security) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.smtp_security = security;
                    form.test = TestState::Idle;
                }
            }
            Message::AccountTest => {
                let Some(form) = self.accounts.form.as_mut() else {
                    return Task::none();
                };
                if form.busy {
                    return Task::none();
                }
                let input = match form.to_input() {
                    Ok(input) => input,
                    Err(error) => {
                        form.test = TestState::Failed(error);
                        return Task::none();
                    }
                };
                form.busy = true;
                form.test = TestState::Testing;
                return Task::perform(
                    async move { api::test_account(&input).await },
                    Message::AccountTested,
                );
            }
            Message::AccountTested(result) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.busy = false;
                    form.test = match result {
                        Ok(()) => TestState::Passed,
                        Err(error) => TestState::Failed(error),
                    };
                }
            }
            Message::AccountSave => {
                let Some(form) = self.accounts.form.as_mut() else {
                    return Task::none();
                };
                if form.busy {
                    return Task::none();
                }
                let input = match form.to_input() {
                    Ok(input) => input,
                    Err(error) => {
                        form.test = TestState::Failed(error);
                        return Task::none();
                    }
                };
                let editing = form.editing.clone();
                form.busy = true;
                form.test = TestState::Testing;
                return Task::perform(save_account(editing, input), Message::AccountSaved);
            }
            Message::AccountSaved(result) => match result {
                Ok(result) => {
                    self.apply_snapshot(result.snapshot);
                    self.accounts.close_form();
                    self.accounts_open = false;
                    let warning = result
                        .warning
                        .map(|warning| self.show_toast(warning))
                        .unwrap_or_else(Task::none);
                    let id = result.account_id;
                    let sync_id = id.clone();
                    let sync =
                        Task::perform(async move { api::sync_account(&sync_id).await }, move |r| {
                            Message::AccountSynced(id.clone(), r)
                        });
                    return Task::batch([warning, sync]);
                }
                Err(error) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.test = TestState::Failed(error.clone());
                    }
                    return self.show_toast(error);
                }
            },
            Message::AccountRemove(id) => {
                // The remove confirmation lives on the account screen, so a
                // remove started from settings hands off to it rather than
                // duplicating the dialog.
                if self.settings_open {
                    self.settings_open = false;
                    self.accounts_open = true;
                    self.accounts.open(&self.snapshot);
                }
                self.accounts.confirm_remove = Some(id);
            }
            Message::AccountSynced(id, result) => match result {
                Ok(snapshot) => {
                    self.apply_snapshot(snapshot);
                    return prefetch_task();
                }
                Err(error) => {
                    log::warn!("first sync {id}: {error}");
                    return self.show_toast(format!("First sync failed: {error}"));
                }
            },
            Message::AccountRemoveConfirmed(id) => {
                self.accounts.confirm_remove = None;
                return Task::perform(
                    async move { api::remove_account(&id).await },
                    Message::AccountRemoved,
                );
            }
            Message::AccountRemoveCancelled => self.accounts.confirm_remove = None,
            Message::AccountRemoved(result) => match result {
                Ok(snapshot) => {
                    self.apply_snapshot(snapshot);
                    self.accounts.open(&self.snapshot);
                    self.accounts.notice = Some("Account removed.".to_string());
                }
                Err(error) => return self.show_toast(error),
            },
            Message::AccountLabelDraft(id, value) => {
                self.accounts.label_drafts.insert(id, value);
            }
            Message::AccountLabelCommit(id) => {
                let Some(label) = self.accounts.label_drafts.get(&id).cloned() else {
                    return Task::none();
                };
                if label.trim().is_empty() {
                    return self.show_toast("Account label is required".to_string());
                }
                return Task::perform(
                    async move { api::rename_account(&id, &label).await },
                    Message::AccountLabelRenamed,
                );
            }
            Message::AccountLabelRenamed(result) => match result {
                Ok(snapshot) => {
                    self.apply_snapshot(snapshot);
                    self.accounts.open(&self.snapshot);
                    self.accounts.notice = Some("Account label updated.".to_string());
                }
                Err(error) => return self.show_toast(error),
            },
            Message::SetAccountColor(id, color) => {
                return Task::perform(
                    async move { api::set_account_color(&id, &color).await },
                    Message::AccountColorSet,
                );
            }
            Message::AccountColorSet(result) => match result {
                Ok(snapshot) => {
                    self.apply_snapshot(snapshot);
                    self.accounts.open(&self.snapshot);
                    self.accounts.notice = Some("Account colour updated.".to_string());
                }
                Err(error) => return self.show_toast(error),
            },
            Message::Error(error) => return self.show_toast(error),
            Message::Toast(message) => return self.show_toast(message),
            Message::ToastExpired(generation) => self.toast.expire(generation),
            Message::Compose => {
                let account = self.selected_account.clone().or_else(|| {
                    self.snapshot
                        .accounts
                        .first()
                        .map(|account| account.id.clone())
                });
                match account {
                    Some(account) => {
                        self.drawer_open = false;
                        self.accounts_open = false;
                        self.compose = Some(ComposeState::new(account));
                        self.compose_origin = Some(ComposeOrigin::List);
                        // A fresh compose is expanded and drag-free: a
                        // replaced session's collapsed or stuck-drag state
                        // must not leak into it.
                        self.compose_collapsed = false;
                        self.compose_dragging = false;
                        self.compose_drag_y = None;
                        if let Some(compose) = self.compose.as_mut() {
                            return delivery_preview_task(compose);
                        }
                    }
                    None => {
                        return self.show_toast("Add an account before composing.".to_string());
                    }
                }
            }
            Message::Reply => return self.reply_or_forward(ReplyKind::Reply),
            Message::ReplyAll => return self.reply_or_forward(ReplyKind::ReplyAll),
            Message::Forward => return self.reply_or_forward(ReplyKind::Forward),
            Message::MarkAllRead => {
                return snapshot_task(async move { api::mark_all_read().await });
            }
            Message::ComposeLoaded(origin, result) => match result {
                Ok(seed) => {
                    self.drawer_open = false;
                    self.accounts_open = false;
                    self.compose = Some(ComposeState::from_message(seed.message, seed.id));
                    self.compose_origin = Some(origin);
                    self.compose_collapsed = false;
                    if let Some(compose) = self.compose.as_mut() {
                        return delivery_preview_task(compose);
                    }
                }
                Err(error) => return self.show_toast(error),
            },
            Message::OpenDraft(id) => {
                return Task::perform(async move { api::draft(&id) }, |result| {
                    Message::ComposeLoaded(
                        ComposeOrigin::List,
                        match result {
                            Ok(Some(entry)) => Ok(ComposeSeed {
                                id: Some(entry.id),
                                message: entry.message,
                            }),
                            Ok(None) => Err("Draft was not found.".to_string()),
                            Err(error) => Err(error),
                        },
                    )
                });
            }
            Message::ComposeField(field, value) => {
                if let Some(compose) = self.compose.as_mut() {
                    compose.apply_field(field, value);
                    if field.is_recipient() {
                        return delivery_preview_task(compose);
                    }
                }
            }
            Message::ComposeDeliveryChecked { generation, result } => {
                if let Some(compose) = self.compose.as_mut() {
                    compose.apply_delivery(generation, result);
                }
            }
            Message::ComposeCaret(field, caret) => {
                let Some(compose) = self.compose.as_mut() else {
                    return Task::none();
                };
                compose.set_recipient_caret(field, caret);
                // One debounce timer per caret/text change. The key makes every
                // earlier timer harmless when it wakes up.
                if let Some(key) = compose.begin_recipient_query() {
                    return Task::perform(
                        async move {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            key
                        },
                        Message::RecipientQueryReady,
                    );
                }
            }
            Message::RecipientQueryReady(key) => {
                let Some(compose) = self.compose.as_ref() else {
                    return Task::none();
                };
                if !compose.is_current_recipient_request(&key) {
                    return Task::none();
                }
                // Strictly local: this never opens a provider session or
                // consults the network. Eight rows is the compose default.
                let query = api::RecipientQuery {
                    sending_account: key.account_id.clone(),
                    text: key.query.clone(),
                    limit: 8,
                };
                return Task::perform(
                    async move {
                        let result = api::suggest_recipients(query);
                        Message::RecipientSuggestionsLoaded { key, result }
                    },
                    |message| message,
                );
            }
            Message::RecipientSuggestionsLoaded { key, result } => {
                let Some(compose) = self.compose.as_mut() else {
                    return Task::none();
                };
                match result {
                    Ok(suggestions) => {
                        compose.apply_suggestions(key, suggestions);
                    }
                    Err(error) => {
                        if compose.is_current_recipient_request(&key) {
                            compose.notice = Some(error);
                        }
                    }
                }
            }
            Message::RecipientSuggestionMoved { key, index } => {
                if let Some(compose) = self.compose.as_mut() {
                    compose.highlight_suggestion(&key, index);
                }
            }
            Message::RecipientSuggestionDismissed(key) => {
                if let Some(compose) = self.compose.as_mut() {
                    compose.dismiss_suggestions(&key);
                }
            }
            Message::RecipientSuggestionChosen { key, index } => {
                let Some(compose) = self.compose.as_mut() else {
                    return Task::none();
                };
                // Touch carries the tapped row; keyboard Enter carries `None`
                // and resolves the row highlighted by now (after any arrows in
                // the same batch) instead of the view-time snapshot.
                match compose.choose_suggestion(&key, index) {
                    Ok(_) => {
                        // Only this explicit choice records evidence. Typing
                        // and merely viewing results never do.
                        let recording = compose.take_pending_selection().map(|address| {
                            let account = key.account_id.clone();
                            Task::perform(
                                async move {
                                    let _ = api::record_recipient_selection(&account, &address);
                                },
                                |_| Message::Noop,
                            )
                        });
                        let delivery = delivery_preview_task(compose);
                        return match recording {
                            Some(recording) => Task::batch([recording, delivery]),
                            None => delivery,
                        };
                    }
                    Err(error) => compose.notice = Some(error),
                }
            }
            Message::ComposeBody(action) => {
                if let Some(compose) = self.compose.as_mut() {
                    // Clicking or typing in the body moves focus out of every
                    // recipient field; dismiss a visible list so it cannot
                    // linger or keep handling keys meant for the message.
                    compose.recipient_focus_lost();
                    compose.body.perform(action);
                }
            }
            Message::ComposeClose | Message::ComposeBack => return self.close_compose(),
            Message::ComposeShowCcBcc => {
                if let Some(compose) = self.compose.as_mut() {
                    compose.show_cc_bcc = true;
                }
            }
            Message::ComposeCollapseToggled => {
                self.compose_collapsed = !self.compose_collapsed;
            }
            Message::ComposeDividerGrabbed => {
                // Active, but anchored by the first move: the divider strip
                // teleports under the cursor as the split changes, so deltas
                // are only meaningful between consecutive move events.
                self.compose_dragging = true;
                self.compose_drag_y = None;
            }
            Message::ComposeDividerDragged { y } => {
                if !self.compose_dragging {
                    return Task::none();
                }
                let Some(last_y) = self.compose_drag_y else {
                    // First move of the drag: seed the anchor, move nothing.
                    self.compose_drag_y = Some(y);
                    return Task::none();
                };
                self.compose_drag_y = Some(y);
                let pane = self.reader_pane_height();
                if pane <= 0.0 {
                    return Task::none();
                }
                let delta = y - last_y;
                let min_share = COMPOSER_MIN_HEIGHT / pane;
                let max_share = ((pane - READER_MIN_HEIGHT) / pane).max(min_share);
                self.compose_split =
                    (self.compose_split - delta / pane).clamp(min_share, max_share);
            }
            Message::ComposeDividerReleased => {
                self.compose_dragging = false;
                self.compose_drag_y = None;
            }
            Message::ComposeSend => {
                let Some(compose) = self.compose.as_mut() else {
                    return Task::none();
                };
                if compose.busy {
                    return Task::none();
                }
                if let Some(error) = compose.blocked_delivery() {
                    let error = error.to_string();
                    compose.notice = Some(error.clone());
                    return self.show_toast(error);
                }
                let message = match compose.outgoing() {
                    Ok(message) => message,
                    Err(error) => {
                        compose.notice = Some(error);
                        return Task::none();
                    }
                };
                if message.recipients().is_empty() {
                    compose.notice = Some("Add at least one recipient.".to_string());
                    return Task::none();
                }
                compose.busy = true;
                compose.notice = None;
                return match compose.id.clone() {
                    // An existing draft sends in place: the same row becomes
                    // the submission, so the draft disappears from Drafts (and
                    // its provider copy is cleaned up after delivery) instead
                    // of lingering as a never-sent draft.
                    Some(id) => Task::perform(
                        async move { api::send_draft(&id, message).await },
                        Message::ComposeSent,
                    ),
                    None => Task::perform(api::send_mail(message), Message::ComposeSent),
                };
            }
            Message::ComposeSent(result) => match result {
                Ok(outcome) => {
                    self.apply_snapshot(outcome.snapshot);
                    self.dismiss_compose();
                    return self.show_toast(if outcome.queued {
                        "Message queued; it will send when you are online.".to_string()
                    } else {
                        "Message sent.".to_string()
                    });
                }
                Err(error) => {
                    if let Some(compose) = self.compose.as_mut() {
                        compose.busy = false;
                        compose.notice = Some(error.clone());
                    }
                    return self.show_toast(error);
                }
            },
            Message::ComposeSaveDraft => {
                let Some(compose) = self.compose.as_mut() else {
                    return Task::none();
                };
                if compose.busy {
                    return Task::none();
                }
                let message = match compose.outgoing() {
                    Ok(message) => message,
                    Err(error) => {
                        compose.notice = Some(error);
                        return Task::none();
                    }
                };
                let id = compose.id.clone();
                compose.busy = true;
                compose.notice = None;
                return match id {
                    Some(id) => Task::perform(
                        async move {
                            api::update_draft(&id, message)?;
                            Ok(id)
                        },
                        Message::ComposeSaved,
                    ),
                    None => Task::perform(
                        async move { api::save_draft(message) },
                        Message::ComposeSaved,
                    ),
                };
            }
            Message::ComposeSaved(result) => match result {
                Ok(_) => {
                    self.dismiss_compose();
                    return self.show_toast("Draft saved.".to_string());
                }
                Err(error) => {
                    if let Some(compose) = self.compose.as_mut() {
                        compose.busy = false;
                        compose.notice = Some(error.clone());
                    }
                    return self.show_toast(error);
                }
            },
            Message::ComposeDiscard => {
                if let Some(id) = self.dismiss_compose().and_then(|compose| compose.id) {
                    return Task::perform(
                        async move { api::discard_draft(&id) },
                        Message::ComposeDiscarded,
                    );
                }
            }
            Message::ComposeDiscarded(result) => match result {
                Ok(snapshot) => self.apply_snapshot(snapshot),
                Err(error) => return self.show_toast(error),
            },
            Message::Settings => {
                self.drawer_open = false;
                self.accounts_open = false;
                self.settings_open = true;
                // The settings list edits labels through the shared account
                // actions, so seed their drafts from the authoritative snapshot.
                self.accounts.open(&self.snapshot);
                // Read the stored settings off the UI thread; `SettingsLoaded`
                // fills in the screen once the query finishes.
                return Task::perform(async { api::settings() }, Message::SettingsLoaded);
            }
            Message::SettingsLoaded(settings) => {
                self.settings = settings;
                self.settings_sync = self.settings.sync_minutes.to_string();
                match self.settings.theme {
                    ThemeMode::Light => self.set_dark(false),
                    ThemeMode::Dark => self.set_dark(true),
                    ThemeMode::System => {
                        return iced::system::theme().map(Message::SystemTheme);
                    }
                }
            }
            Message::CloseSettings => {
                self.settings_open = false;
                self.advanced_open = false;
            }
            Message::OpenAdvanced => self.advanced_open = true,
            Message::CloseAdvanced => self.advanced_open = false,
            Message::Advanced(row) => {
                use crate::screens::advanced::Row;
                match row {
                    Row::Backup => {
                        return Task::perform(api::backup_config(), Message::BackupDone);
                    }
                    Row::Restore => {
                        // Backups written by a previous install are hidden from
                        // the scoped query until "All files access" is granted,
                        // so the permission is checked before listing.
                        return Task::perform(
                            async { crate::storage::has_all_files_access() },
                            Message::RestoreAccessChecked,
                        );
                    }
                    Row::FactoryReset => self.confirm_reset = true,
                }
            }
            Message::BackupDone(result) => {
                return self.show_toast(crate::screens::advanced::backup_message(&result));
            }
            Message::BackupsListed(result) => match result {
                Ok(names) if names.is_empty() => {
                    return self.show_toast(crate::screens::advanced::NO_BACKUPS.to_string());
                }
                Ok(names) => self.restore_picker = Some(names),
                Err(error) => return self.show_toast(error),
            },
            Message::RestoreAccessChecked(granted) => {
                if granted {
                    return Task::perform(api::list_backups(), Message::BackupsListed);
                }
                return Task::perform(
                    async { crate::storage::request_all_files_access() },
                    Message::RestoreAccessRequested,
                );
            }
            Message::RestoreAccessRequested(result) => {
                let message = match result {
                    Ok(()) => crate::screens::advanced::NEEDS_ALL_FILES_ACCESS.to_string(),
                    Err(error) => error,
                };
                return self.show_toast(message);
            }
            Message::RestoreChosen(name) => {
                // The picker closes and the confirmation opens; nothing is
                // replaced until Restore is confirmed.
                self.restore_picker = None;
                self.restore_confirm = Some(name);
            }
            Message::RestoreConfirmed => {
                let Some(name) = self.restore_confirm.take() else {
                    return Task::none();
                };
                let restore_name = name.clone();
                return Task::perform(
                    async move { api::restore_config(restore_name).await },
                    move |result| Message::RestoreDone(name.clone(), result),
                );
            }
            Message::RestoreCancelled => {
                self.restore_picker = None;
                self.restore_confirm = None;
            }
            Message::RestoreDone(name, result) => {
                let message = crate::screens::advanced::restore_message(&result, &name);
                self.restore_picker = None;
                self.restore_confirm = None;
                if let Ok(outcome) = result {
                    self.apply_config_outcome(outcome);
                }
                return self.show_toast(message);
            }
            Message::ResetConfirmed => {
                self.confirm_reset = false;
                return Task::perform(api::factory_reset(), Message::ResetDone);
            }
            Message::ResetCancelled => self.confirm_reset = false,
            Message::ResetDone(result) => {
                self.confirm_reset = false;
                match result {
                    Ok(outcome) => {
                        let mut message = "The app was reset.".to_string();
                        for warning in &outcome.warnings {
                            message.push(' ');
                            message.push_str(warning);
                        }
                        self.apply_config_outcome(outcome);
                        return self.show_toast(message);
                    }
                    Err(error) => return self.show_toast(error),
                }
            }
            Message::SettingsSyncChanged(value) => self.settings_sync = value,
            Message::SettingsNotificationsToggled(on) => self.settings.notifications = on,
            Message::SettingsBackgroundSyncToggled(on) => self.settings.background_sync = on,
            Message::SettingsPrefetchToggled(on) => self.settings.prefetch_bodies = on,
            Message::SettingsThemeChanged(mode) => {
                self.settings.theme = mode;
                match mode {
                    ThemeMode::Light => self.set_dark(false),
                    ThemeMode::Dark => self.set_dark(true),
                    ThemeMode::System => {
                        return iced::system::theme().map(Message::SystemTheme);
                    }
                }
            }
            Message::SettingsListStyleChanged(style) => self.settings.list_style = style,
            Message::SettingsCollapseBarToggled(on) => {
                self.settings.collapse_app_bar = on;
                // Turning it off must not strand a half-hidden bar.
                self.list_bar.reset();
                self.reader_bar.reset();
            }
            Message::SettingsHtmlEngineChanged(engine) => self.settings.html_engine = engine,
            Message::WindowScale(scale) => {
                if scale.is_finite() && scale > 0.0 {
                    self.html.window_scale = Some(scale);
                }
            }
            Message::HtmlRendered(key, result) => return self.apply_html_render(key, result),
            Message::HtmlTap(page, x, y) => return self.html_tap(page, x, y),
            Message::HtmlToggleSimplified(message) => self.toggle_simplified(message),
            Message::HtmlLoadRemote(message) => {
                self.html.remote.insert(message);
            }
            Message::SettingsSave => {
                let minutes = self
                    .settings_sync
                    .trim()
                    .parse()
                    .unwrap_or(self.settings.sync_minutes);
                self.settings.sync_minutes = Settings::clamp_minutes(minutes);
                self.settings_sync = self.settings.sync_minutes.to_string();
                // Write the settings off the UI thread; `SettingsSaved` reports
                // the result and reschedules background sync.
                let settings = self.settings.clone();
                return Task::perform(
                    async move { api::save_settings(&settings) },
                    Message::SettingsSaved,
                );
            }
            Message::LearningPause(id, paused) => {
                let copy = if paused {
                    "Recipient learning paused."
                } else {
                    "Recipient learning resumed."
                };
                return Task::perform(
                    async move { api::pause_learning(&id, paused) },
                    move |result| Message::LearningActionDone(copy.to_string(), result),
                );
            }
            Message::LearningClear(id) => {
                self.learning_confirm = Some(LearningConfirm::Clear(id));
            }
            Message::LearningRebuild(id) => {
                self.learning_confirm = Some(LearningConfirm::Rebuild(id));
            }
            Message::LearningClearConfirmed => {
                let Some(LearningConfirm::Clear(id)) = self.learning_confirm.take() else {
                    return Task::none();
                };
                return Task::perform(
                    async move { api::clear_learned_recipients(&id) },
                    |result| {
                        Message::LearningActionDone(
                            "Recipient suggestions cleared.".to_string(),
                            result,
                        )
                    },
                );
            }
            Message::LearningRebuildConfirmed => {
                let Some(LearningConfirm::Rebuild(id)) = self.learning_confirm.take() else {
                    return Task::none();
                };
                return Task::perform(
                    async move { api::rebuild_learned_recipients(&id) },
                    |result| {
                        Message::LearningActionDone(
                            "Recipient suggestions rebuilt.".to_string(),
                            result,
                        )
                    },
                );
            }
            Message::LearningActionCancelled => self.learning_confirm = None,
            Message::LearningActionDone(copy, result) => match result {
                Ok(()) => {
                    let toast = self.show_toast(copy);
                    return Task::batch([
                        toast,
                        Task::perform(async { api::snapshot() }, Message::Snapshot),
                    ]);
                }
                Err(error) => return self.show_toast(error),
            },
            Message::SettingsSaved(result) => match result {
                Ok(()) => {
                    crate::platform::apply_background_sync(
                        self.settings.background_sync,
                        self.settings.sync_minutes,
                    );
                    return self.show_toast("Settings saved.".to_string());
                }
                Err(error) => return self.show_toast(error),
            },
            Message::SystemTheme(mode) => {
                if self.settings.theme == ThemeMode::System
                    && let Some(dark) = system_theme_dark(mode)
                {
                    self.set_dark(dark);
                }
            }
            Message::Noop => {}
        }

        Task::none()
    }

    /// Build a reply or forward prefill from the open conversation.
    fn reply_or_forward(&mut self, kind: ReplyKind) -> Task<Message> {
        let Some(thread_id) = self
            .snapshot
            .selected_conversation
            .as_ref()
            .map(|detail| detail.thread_id.clone())
        else {
            return Task::none();
        };
        Task::perform(
            async move {
                match kind {
                    ReplyKind::Reply => api::compose_reply(&thread_id),
                    ReplyKind::ReplyAll => api::compose_reply_all(&thread_id),
                    ReplyKind::Forward => api::compose_forward(&thread_id),
                }
            },
            |result| {
                Message::ComposeLoaded(
                    ComposeOrigin::Reader,
                    result.map(|message| ComposeSeed { id: None, message }),
                )
            },
        )
    }

    /// Remove the compose surface and forget where it was opened from.
    /// Returns the removed state so callers can read it before it is gone.
    fn dismiss_compose(&mut self) -> Option<ComposeState> {
        self.compose_origin = None;
        self.compose_collapsed = false;
        self.compose_dragging = false;
        self.compose_drag_y = None;
        self.compose.take()
    }

    /// Close the compose surface. A non-empty form is saved as a draft through
    /// the normal save path so typed text is not silently discarded; the
    /// surface stays open until the save result arrives. An empty form closes
    /// immediately, and a form whose recipients do not parse stays open with a
    /// notice instead of being dropped.
    fn close_compose(&mut self) -> Task<Message> {
        let Some(compose) = self.compose.as_ref() else {
            return Task::none();
        };
        // A send or save is already in flight; the Cancel action closes the
        // surface without starting a second one.
        if compose.busy {
            self.dismiss_compose();
            return Task::none();
        }
        if compose.is_empty() || compose.is_unchanged_draft() {
            self.dismiss_compose();
            return Task::none();
        }
        let outgoing = compose.outgoing();
        let id = compose.id.clone();
        match outgoing {
            Ok(message) => {
                if let Some(compose) = self.compose.as_mut() {
                    compose.busy = true;
                    compose.notice = None;
                }
                match id {
                    Some(id) => Task::perform(
                        async move {
                            api::update_draft(&id, message)?;
                            Ok(id)
                        },
                        Message::ComposeSaved,
                    ),
                    None => Task::perform(
                        async move { api::save_draft(message) },
                        Message::ComposeSaved,
                    ),
                }
            }
            Err(error) => {
                // Never drop typed text: keep the composer open and say what
                // stops the save. Discard is still available to throw it away.
                if let Some(compose) = self.compose.as_mut() {
                    compose.notice = Some(format!(
                        "{error}. Fix the recipient to save this draft, or discard it."
                    ));
                }
                Task::none()
            }
        }
    }

    /// Apply a light/dark change to the shell and, on Android, the system-bar
    /// icon polarity. A no-op off Android.
    pub(crate) fn set_dark(&mut self, dark: bool) {
        self.dark = dark;
        iced_android::set_system_bars_dark(dark);
    }

    fn select_folder(&mut self, folder: FolderId) -> Task<Message> {
        self.drawer_open = false;
        snapshot_task(async move { api::select_folder(&folder).await })
    }

    /// The thread id of the conversation open in the reader, if any.
    fn open_thread(&self) -> Option<ThreadId> {
        self.snapshot
            .selected_conversation
            .as_ref()
            .map(|detail| detail.thread_id.clone())
    }

    /// The account's spam folder, when it has one. Used by Report spam and
    /// Block sender.
    fn junk_folder(&self, account: &AccountId) -> Option<FolderId> {
        self.snapshot
            .sections
            .iter()
            .find(|section| &section.account_id == account)?
            .folders
            .iter()
            .find(|folder| folder.kind == FolderKind::Junk)
            .map(|folder| folder.id.clone())
    }

    /// Return to the list, re-selecting the current view so the reader clears.
    fn reader_back(&mut self) -> Task<Message> {
        if self.snapshot.unified_selected {
            snapshot_task(api::select_unified())
        } else if let Some(folder) = self.snapshot.selected_folder.clone() {
            snapshot_task(async move { api::select_folder(&folder).await })
        } else {
            Task::none()
        }
    }

    /// Desktop keyboard shortcuts. Only keys no widget consumed arrive here,
    /// so typing in a field never triggers them.
    fn shortcut(
        &mut self,
        key: iced::keyboard::Key,
        modifiers: iced::keyboard::Modifiers,
    ) -> Task<Message> {
        use iced::keyboard::Key;
        use iced::keyboard::key::Named;
        if modifiers.command() && matches!(key, Key::Named(Named::Enter)) && self.compose.is_some()
        {
            return Task::done(Message::ComposeSend);
        }
        if modifiers.command() || modifiers.alt() {
            return Task::none();
        }
        if matches!(key, Key::Named(Named::Escape)) {
            return Task::done(Message::Back);
        }
        // The rest act on the list and reader, not over the composer.
        if self.compose.is_some() {
            return Task::none();
        }
        let reading = self.snapshot.selected_conversation.is_some();
        let message = match key.as_ref() {
            Key::Character("c") => Message::Compose,
            Key::Character("/") => Message::OpenSearch,
            Key::Character("j") => return self.step_conversation(1),
            Key::Character("k") => return self.step_conversation(-1),
            Key::Character("r") if reading => Message::Reply,
            Key::Character("a") if reading => Message::ReplyAll,
            Key::Character("f") if reading => Message::Forward,
            Key::Character("e") if reading => Message::ArchiveConversation,
            Key::Character("#") if reading => Message::TrashConversation,
            Key::Named(Named::Delete) if reading => Message::TrashConversation,
            Key::Character("u") if reading => Message::MarkUnread,
            _ => return Task::none(),
        };
        Task::done(message)
    }

    /// Open the next (`step > 0`) or previous conversation in the list.
    fn step_conversation(&mut self, step: isize) -> Task<Message> {
        let threads: Vec<ThreadId> = if self.search.trim().is_empty() {
            self.snapshot
                .conversations
                .iter()
                .map(|row| row.thread_id.clone())
                .collect()
        } else {
            self.search_results
                .iter()
                .map(|hit| hit.thread_id.clone())
                .collect()
        };
        if threads.is_empty() {
            return Task::none();
        }
        let current = self
            .snapshot
            .selected_conversation
            .as_ref()
            .and_then(|detail| threads.iter().position(|id| *id == detail.thread_id));
        let next = match current {
            Some(index) => index.saturating_add_signed(step).min(threads.len() - 1),
            None => 0,
        };
        if current == Some(next) {
            return Task::none();
        }
        Task::done(Message::OpenConversation(threads[next].clone()))
    }

    /// Run the current query on the API's blocking search path. An empty query
    /// deliberately skips SQLite: the list falls back to recent mail.
    fn run_search(&mut self) -> Task<Message> {
        if self.search.trim().is_empty() {
            self.search_results.clear();
            return Task::none();
        }
        let query = self.search.clone();
        let scope = self.search_scope.clone();
        let completed = query.clone();
        let completed_scope = scope.clone();
        Task::perform(
            async move {
                // Coalesce typing bursts; a later keystroke supersedes this
                // request through the API generation guard.
                tokio::time::sleep(Duration::from_millis(150)).await;
                api::search_mail(&query, scope).await
            },
            move |result| Message::SearchResults {
                query: completed.clone(),
                scope: completed_scope.clone(),
                result,
            },
        )
    }

    pub(crate) fn subscription(&self) -> Subscription<Message> {
        // Only follow the OS palette while the user chose "System"; an explicit
        // Light/Dark choice must not be overridden by a desktop theme change.
        let system_theme = if self.settings.theme == ThemeMode::System {
            iced::system::theme_changes().map(Message::SystemTheme)
        } else {
            Subscription::none()
        };
        // The spinner animates while a body loads and while any sync runs (the
        // list app bar shows it in place of the refresh button).
        // Each tick rebuilds the whole view, so the small toolbar spinner a
        // long sync shows ticks at half the rate of the reader's body spinner.
        let reader_spinning = self.html.pending.is_some()
            || self
                .snapshot
                .selected_conversation
                .as_ref()
                .is_some_and(|d| {
                    d.messages
                        .iter()
                        .any(|m| matches!(m.body, Some(api::MessageBody::Loading)))
                });
        let spin_every = if reader_spinning {
            Some(Duration::from_millis(80))
        } else if self.syncing() {
            Some(Duration::from_millis(160))
        } else {
            None
        };
        Subscription::batch([
            match spin_every {
                Some(every) => iced::time::every(every).map(|_| Message::Spin),
                None => Subscription::none(),
            },
            window::resize_events().map(|(_, size)| Message::Resized(size)),
            iced::keyboard::listen().filter_map(|event| match event {
                iced::keyboard::Event::KeyPressed { key, modifiers, .. } => {
                    Some(Message::Shortcut(key, modifiers))
                }
                _ => None,
            }),
            system_theme,
            // Edge-to-edge is mandatory on Android 15+. The window covers the
            // whole screen, so the root view pads by these insets to stay clear
            // of the status bar, navigation bar, cutout, and soft keyboard.
            // Other platforms return an empty subscription.
            iced_android::insets().map(Message::Insets),
            // Android reports the user's font-size setting; desktop emits none.
            iced_android::system_scale().map(Message::SystemScale),
            Subscription::run(core_events),
            iced::time::every(Duration::from_secs(30)).map(|_| Message::Tick),
            // Android's WorkManager owns periodic sync there; the desktop has
            // no OS scheduler, so the running app syncs on the same interval.
            if cfg!(not(target_os = "android")) && self.settings.background_sync {
                let minutes = u64::from(self.settings.sync_minutes.max(1));
                iced::time::every(Duration::from_secs(minutes * 60)).map(|_| Message::AutoSync)
            } else {
                Subscription::none()
            },
            // One frame per ~16 ms while the app bar slides back in.
            if self.list_bar.animating() || self.reader_bar.animating() {
                iced::time::every(Duration::from_millis(16)).map(|_| Message::BarTick)
            } else {
                Subscription::none()
            },
            // Only poll for the scrollbar fade while a scroll is still recent.
            if self.scroll_last.is_some() {
                iced::time::every(Duration::from_millis(100)).map(|_| Message::ScrollTick)
            } else {
                Subscription::none()
            },
            // Android 13+ stops calling `onBackPressed` once
            // `enableOnBackInvokedCallback` is set; iced_android registers the
            // system callback and reports the gesture as a `BrowserBack` key
            // press instead (see its `nativeBack`). Map it to the same Back
            // message the `nativeBack`/`onBackPressedEvent` JNI exports use so
            // the gesture closes the innermost surface. Desktop never emits
            // `BrowserBack`.
            iced::keyboard::listen().filter_map(|event| match event {
                // Desktop Escape and the Android Back gesture both close the
                // innermost surface.
                iced::keyboard::Event::KeyPressed {
                    key:
                        iced::keyboard::Key::Named(
                            iced::keyboard::key::Named::Escape
                            | iced::keyboard::key::Named::BrowserBack,
                        ),
                    ..
                } => Some(Message::Back),
                _ => None,
            }),
        ])
    }
}

/// Debounced recipient-delivery preview for compose. The generation makes an
/// older response harmless if the user is still typing.
fn delivery_preview_task(compose: &mut ComposeState) -> Task<Message> {
    let Some((generation, message)) = compose.begin_delivery_check() else {
        return Task::none();
    };
    Task::perform(
        async move {
            tokio::time::sleep(Duration::from_millis(450)).await;
            api::preview_delivery(&message).await
        },
        move |result| Message::ComposeDeliveryChecked { generation, result },
    )
}

fn provider_available(snapshot: &ModelSnapshot, provider: &str) -> bool {
    snapshot
        .available_providers
        .iter()
        .any(|available| available == provider)
}

/// Drive one native Google sign-in to completion and commit it.
///
/// `switch_backend` is the only path that converts an existing IMAP account and
/// is gated by `can_switch_backend` before the browser/consent UI opens.
/// Existing native accounts are re-authenticated; new accounts are created by
/// `finish_auth`. Android results are polled from the validated JNI inbox so
/// Cancel remains responsive; desktop waits on the loopback redirect.
async fn google_auth(
    account: Option<AccountId>,
    enable_contacts: bool,
    switch_backend: bool,
) -> Result<Option<ModelSnapshot>, String> {
    if !api::provider_available(GMAIL_PROVIDER)? {
        return Err("Native Google is not available in this build".to_string());
    }
    if let (Some(id), true) = (&account, switch_backend) {
        api::can_switch_backend(id)?;
    }
    let progress = api::begin_auth(AuthRequest {
        provider: ProviderId::from(GMAIL_PROVIDER),
        account: account.clone(),
        enable_contacts,
    })
    .await?;
    let AuthProgress::Challenge { attempt, challenge } = progress else {
        return Err("Google sign-in returned no interactive step".to_string());
    };
    let AuthChallenge::Browser(browser) = challenge else {
        return Err("Google sign-in returned an unsupported challenge".to_string());
    };
    let progress = if browser.url.starts_with("pige-google-android:") {
        wait_for_android_auth(&attempt).await?
    } else {
        api::open_url(&browser.url)?;
        api::await_platform_auth(&attempt).await?
    };
    match progress {
        AuthProgress::Cancelled => Ok(None),
        AuthProgress::Complete(authenticated) => {
            let (id, snapshot) =
                api::finish_auth_with_contacts(authenticated, enable_contacts).await?;
            let snapshot = match api::sync_account(&id).await {
                Ok(synced) => synced,
                Err(error) => {
                    log::warn!("first Google sync: {error}");
                    snapshot
                }
            };
            Ok(Some(snapshot))
        }
        AuthProgress::Challenge { .. } => {
            Err("Google sign-in needs another step; start again".to_string())
        }
    }
}

/// Start Proton sign-in. A reconnect first tries the stored session resume
/// (which unlocks keys from the protected mailbox key); if that reports a
/// missing/expired session, the interactive password/TOTP/mailbox-password
/// flow starts instead. A new account always uses the username-first entry
/// point because `AuthRequest` carries no email.
async fn proton_start(
    account: Option<AccountId>,
    email: String,
    enable_contacts: bool,
    resume: bool,
) -> Result<AuthProgress, String> {
    if !api::provider_available(PROTON_PROVIDER)? {
        return Err("Native Proton is not available in this build".to_string());
    }
    if resume && let Some(id) = account.as_ref() {
        match api::resume_auth(id).await {
            Ok(progress) => return Ok(progress),
            Err(error) => log::debug!("Proton resume needs interactive sign-in: {error}"),
        }
    }
    let email = email.trim().to_string();
    if email.is_empty() {
        return Err("Enter your Proton account email first.".to_string());
    }
    api::begin_auth_with_username(
        ProviderId::from(PROTON_PROVIDER),
        email,
        account,
        enable_contacts,
    )
    .await
}

/// Answer the current Proton challenge. The challenge type selects the
/// provider-neutral answer variant; the answer itself never leaves this task
/// except through the protected auth service.
async fn proton_answer(
    attempt: AuthAttemptId,
    challenge: AuthChallenge,
    answer: String,
) -> Result<AuthProgress, String> {
    let secret = pige_core::auth::secrecy::SecretString::from(answer);
    let answer = match challenge {
        AuthChallenge::Password { .. } => AuthAnswer::Password(secret),
        AuthChallenge::Totp => AuthAnswer::Totp(secret),
        AuthChallenge::MailboxPassword => AuthAnswer::MailboxPassword(secret),
        AuthChallenge::HumanVerification(_) => {
            AuthAnswer::HumanVerification(pige_core::auth::HumanVerificationAnswer {
                token: pige_core::auth::secrecy::ExposeSecret::expose_secret(&secret).to_string(),
            })
        }
        AuthChallenge::Unsupported { .. } | AuthChallenge::Browser(_) => {
            return Err("This Proton sign-in step needs no answer; start again.".to_string());
        }
    };
    api::answer_auth(&attempt, answer).await
}

async fn proton_finish(
    authenticated: pige_core::auth::AuthenticatedAccount,
    enable_contacts: bool,
) -> Result<Option<ModelSnapshot>, String> {
    log::info!("proton auth: committing the authenticated account");
    let (id, snapshot) = api::finish_auth_with_contacts(authenticated, enable_contacts).await?;
    log::info!("proton auth: account committed; running the first sync");
    let snapshot = match api::sync_account(&id).await {
        Ok(synced) => synced,
        Err(error) => {
            log::warn!("first Proton sync: {error}");
            snapshot
        }
    };
    log::info!("proton auth: first sync finished");
    Ok(Some(snapshot))
}

async fn wait_for_android_auth(attempt: &AuthAttemptId) -> Result<AuthProgress, String> {
    // Five minutes matches the attempt TTL; polling does not hold the auth
    // service lock, so the user can still cancel.
    for _ in 0..600 {
        if let Some(progress) = api::poll_platform_auth(attempt).await? {
            return Ok(progress);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let _ = api::cancel_auth(attempt).await;
    Err("Google sign-in timed out; start again".to_string())
}

/// Toggle the two People sources. Enabling is a new authorization (the scopes
/// are not assumed from the mail grant); disabling only changes sync intent and
/// keeps cached contacts.
async fn set_google_contacts(
    account: AccountId,
    enabled: bool,
) -> Result<Option<ModelSnapshot>, String> {
    if enabled {
        return google_auth(Some(account), true, false).await;
    }
    for source in [
        pige_core::account::GOOGLE_SAVED_CONTACTS_SOURCE_ID,
        pige_core::account::GOOGLE_OTHER_CONTACTS_SOURCE_ID,
    ] {
        api::set_contact_sync(&account, &ContactSourceId::from(source), false)?;
    }
    Ok(Some(api::snapshot()))
}

/// Validate and save only. AccountSaved schedules the first sync separately.
async fn save_account(
    editing: Option<AccountId>,
    input: AccountInput,
) -> Result<AccountSaveResult, String> {
    api::test_account(&input).await?;

    let mut warning = None;
    let (id, snapshot) = match editing {
        Some(id) => {
            let snapshot = match api::update_account(&id, input.clone()).await {
                Ok(snapshot) => snapshot,
                Err(error) if credentials_unavailable(&error) => {
                    warning = Some(session_only_warning());
                    api::update_account_with_session(&id, input.clone()).await?
                }
                Err(error) => return Err(error),
            };
            (id, snapshot)
        }
        None => match api::add_account_and_id(input.clone()).await {
            Ok(added) => added,
            Err(error) if credentials_unavailable(&error) => {
                warning = Some(session_only_warning());
                api::add_account_with_session_and_id(input.clone()).await?
            }
            Err(error) => return Err(error),
        },
    };

    Ok(AccountSaveResult {
        snapshot,
        warning,
        account_id: id,
    })
}

/// Map the OS theme preference to the shell's dark flag. `None` (the platform
/// did not report a preference) leaves the current choice alone.
fn system_theme_dark(mode: iced::theme::Mode) -> Option<bool> {
    match mode {
        iced::theme::Mode::Light => Some(false),
        iced::theme::Mode::Dark => Some(true),
        iced::theme::Mode::None => None,
    }
}

fn session_only_warning() -> String {
    "Secret Service is unavailable. The account password is kept for this session only and will not be saved after pige exits.".to_string()
}

/// Deliver sync results before starting downloads, so prefetch cannot delay UI.
pub(crate) fn synced_with_prefetch(
    future: impl Future<Output = Result<ModelSnapshot, String>> + Send + 'static,
) -> Task<Message> {
    Task::perform(future, Message::Synced)
}

pub(crate) fn prefetch_task() -> Task<Message> {
    Task::perform(api::prefetch_bodies(), |_| Message::Noop)
}

fn snapshot_task(
    future: impl Future<Output = Result<ModelSnapshot, String>> + Send + 'static,
) -> Task<Message> {
    Task::perform(future, |result| match result {
        Ok(snapshot) => Message::Snapshot(snapshot),
        Err(error) => Message::Error(error),
    })
}

/// The open conversation's newest message id with its attachment descriptors,
/// in MIME order, for Save all. Earlier messages carry no descriptors yet, so
/// their bodies only ever expose the newest message's attachments.
fn open_message_attachments(snapshot: &ModelSnapshot) -> Option<(MessageId, Vec<AttachmentPart>)> {
    let detail = snapshot.selected_conversation.as_ref()?;
    let latest = detail.messages.first()?;
    if latest.attachments.is_empty() {
        return None;
    }
    Some((latest.id.clone(), latest.attachments.clone()))
}

/// Native save dialogs (rfd). The dialogs run as iced Tasks so their results
/// arrive as messages and never block `view()`. Android replaces this branch
/// with the SAF equivalents in a later slice.
#[cfg(not(target_os = "android"))]
fn save_attachment_dialog(
    message: MessageId,
    part: String,
    filename: String,
    _content_type: String,
) -> Task<Message> {
    Task::perform(
        async move {
            rfd::AsyncFileDialog::new()
                .set_file_name(&filename)
                .save_file()
                .await
                .map(|file| file.path().to_path_buf())
        },
        move |destination| Message::SaveAttachmentChosen {
            message: message.clone(),
            part: part.clone(),
            destination,
        },
    )
}

/// The Save all folder picker. The chosen folder receives one file per
/// attachment, overwriting existing files.
#[cfg(not(target_os = "android"))]
fn save_all_folder_dialog() -> Task<Message> {
    Task::perform(
        async move {
            rfd::AsyncFileDialog::new()
                .pick_folder()
                .await
                .map(|folder| folder.path().to_path_buf())
        },
        Message::SaveAllFolderChosen,
    )
}

/// Android hands the save request to the SAF bridge. The picked target comes
/// back as a core event; the bytes are then delivered in one bridge call.
#[cfg(target_os = "android")]
fn save_attachment_dialog(
    message: MessageId,
    part: String,
    filename: String,
    content_type: String,
) -> Task<Message> {
    match crate::platform::attachment_picker() {
        Some(picker) => open_attachment_save_dialog(picker, message, part, filename, content_type),
        None => Task::done(Message::Error(
            "Saving attachments is unavailable.".to_string(),
        )),
    }
}

/// Android opens the SAF document-tree picker for Save all.
#[cfg(target_os = "android")]
fn save_all_folder_dialog() -> Task<Message> {
    match crate::platform::attachment_picker() {
        Some(picker) => open_save_all_tree_dialog(picker),
        None => Task::done(Message::Error("Save all is unavailable.".to_string())),
    }
}

/// Launch the SAF create-document picker for one attachment and remember the
/// request, so the picked target can be paired with this part. The result
/// arrives as a core event mapped to [`Message::AttachmentDestinationPicked`].
/// Host builds never call this (their dialogs are rfd Tasks), but the dispatch
/// tests do; hence the dead-code allowance there.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn open_attachment_save_dialog(
    picker: std::sync::Arc<dyn pige_core::platform::DocumentPicker>,
    message: MessageId,
    part: String,
    filename: String,
    content_type: String,
) -> Task<Message> {
    let request = crate::platform::next_save_request();
    if let Err(error) = picker.request_create_document(&request, &filename, &content_type) {
        return Task::done(Message::Error(format!("open save dialog: {error}")));
    }
    crate::platform::record_pending_save(
        request,
        crate::platform::PendingSave::Single {
            message,
            part,
            filename,
            content_type,
        },
    );
    Task::none()
}

/// Launch the SAF tree picker for Save all and remember the request. Host
/// builds never call this; the dispatch tests do.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn open_save_all_tree_dialog(
    picker: std::sync::Arc<dyn pige_core::platform::DocumentPicker>,
) -> Task<Message> {
    let request = crate::platform::next_save_request();
    if let Err(error) = picker.request_open_tree(&request) {
        return Task::done(Message::Error(format!("open Save all picker: {error}")));
    }
    crate::platform::record_pending_save(request, crate::platform::PendingSave::All);
    Task::none()
}

/// Pair a SAF picker result with its pending request and schedule the bridge
/// writes. A cancelled picker and a result for a superseded request write
/// nothing; the picked target is used once and never stored.
fn attachment_save_picked(
    picker: Option<std::sync::Arc<dyn pige_core::platform::DocumentPicker>>,
    request: String,
    uri: Option<String>,
    open: Option<(MessageId, Vec<AttachmentPart>)>,
) -> Task<Message> {
    let Some(picker) = picker else {
        log::warn!("attachment save result ignored: no platform picker");
        return Task::none();
    };
    let Some(pending) = crate::platform::take_pending_save(&request) else {
        return Task::none();
    };
    let Some(uri) = uri else {
        return Task::none();
    };
    match pending {
        crate::platform::PendingSave::Single {
            message,
            part,
            filename,
            content_type,
        } => {
            let display = filename.clone();
            Task::perform(
                async move {
                    api::save_attachment_to_uri(
                        &message,
                        &part,
                        &uri,
                        &filename,
                        &content_type,
                        picker.as_ref(),
                    )
                    .await
                },
                move |result| Message::AttachmentSavedToUri(result.map(|()| display)),
            )
        }
        crate::platform::PendingSave::All => {
            let Some((message, parts)) = open else {
                // The conversation closed while the tree picker was open.
                return Task::none();
            };
            Task::perform(
                async move {
                    api::save_attachments_to_tree(&message, &parts, &uri, picker.as_ref())
                        .await
                        .map(|()| parts.len())
                },
                Message::AttachmentsSavedToTree,
            )
        }
    }
}

fn core_events() -> impl iced::futures::Stream<Item = Message> {
    use iced::futures::SinkExt;

    iced::stream::channel::<Message>(
        64,
        |mut output: iced::futures::channel::mpsc::Sender<Message>| async move {
            let mut events = api::subscribe();
            loop {
                match events.recv().await {
                    Ok(event) => {
                        let message = match event {
                            api::CoreEvent::Error(error) => Message::Error(error),
                            api::CoreEvent::BackPressed => Message::Back,
                            api::CoreEvent::AttachmentDestinationPicked { request, uri } => {
                                Message::AttachmentDestinationPicked { request, uri }
                            }
                            _ => Message::Snapshot(api::snapshot()),
                        };
                        if output.send(message).await.is_err() {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        log::warn!("ui fell {skipped} core events behind; refreshing snapshot");
                        if output
                            .send(Message::Snapshot(api::snapshot()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        },
    )
}

/// Which compose prefill the reader asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplyKind {
    Reply,
    ReplyAll,
    Forward,
}

/// Feed a list's scroll offset to its collapsing app bar, when the setting is on.
fn follow_scroll(
    bar: &mut crate::components::collapsing_bar::CollapsingBar,
    enabled: bool,
    offset: f32,
) {
    if enabled {
        let height = crate::theme::active().metrics.app_bar_height;
        bar.scrolled(offset, height, std::time::Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pending save request is process-global; dispatch tests take this
    /// lock so parallel tests cannot supersede each other's dialogs.
    static DISPATCH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A bridge that records the requests the dispatch layer makes. The real
    /// Android picker forwards these to `PigeBridge`.
    #[derive(Default)]
    struct FakePicker {
        calls: std::sync::Mutex<Vec<String>>,
        fail_launch: bool,
    }

    impl FakePicker {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl pige_core::platform::DocumentPicker for FakePicker {
        fn request_create_document(
            &self,
            request: &str,
            filename: &str,
            mime: &str,
        ) -> pige_core::platform::Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("create {request} {filename} {mime}"));
            if self.fail_launch {
                Err("bridge down".into())
            } else {
                Ok(())
            }
        }

        fn request_open_tree(&self, request: &str) -> pige_core::platform::Result<()> {
            self.calls.lock().unwrap().push(format!("tree {request}"));
            Ok(())
        }

        fn write_to_uri(
            &self,
            uri: &str,
            name: &str,
            mime: &str,
            bytes: &[u8],
        ) -> pige_core::platform::Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("write {uri} {name} {mime} {}", bytes.len()));
            Ok(())
        }
    }

    fn picker() -> std::sync::Arc<dyn pige_core::platform::DocumentPicker> {
        std::sync::Arc::new(FakePicker::default())
    }

    fn message_summary(id: &str, attachments: Vec<AttachmentPart>) -> api::MessageSummary {
        api::MessageSummary {
            id: MessageId(id.into()),
            sender: "Ada".into(),
            sender_email: "ada@example.com".into(),
            to: "Me".into(),
            date: 0,
            snippet: String::new(),
            flags: pige_core::mail::Flags::default(),
            has_attachments: !attachments.is_empty(),
            attachments,
            body: Some(api::MessageBody::Loading),
            signature: pige_core::providers::SignatureStatus::NotApplicable,
        }
    }

    #[test]
    fn launching_the_saf_save_dialog_records_the_request_and_names_the_file() {
        let _guard = DISPATCH_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::platform::clear_pending_save_for_test();
        let picker = std::sync::Arc::new(FakePicker::default());

        let task = open_attachment_save_dialog(
            picker.clone(),
            MessageId("m1".into()),
            "part-1".into(),
            "report.pdf".into(),
            "application/pdf".into(),
        );

        assert_eq!(task.units(), 0, "the picked target arrives as a core event");
        let (request, pending) = crate::platform::pending_save_for_test().expect("pending save");
        assert_eq!(
            pending,
            crate::platform::PendingSave::Single {
                message: MessageId("m1".into()),
                part: "part-1".into(),
                filename: "report.pdf".into(),
                content_type: "application/pdf".into(),
            }
        );
        assert_eq!(
            picker.calls(),
            vec![format!("create {request} report.pdf application/pdf")]
        );
    }

    #[test]
    fn a_failed_launch_reports_an_error_and_records_nothing() {
        let _guard = DISPATCH_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::platform::clear_pending_save_for_test();
        let picker = std::sync::Arc::new(FakePicker {
            fail_launch: true,
            ..FakePicker::default()
        });

        let task = open_attachment_save_dialog(
            picker,
            MessageId("m1".into()),
            "part-1".into(),
            "report.pdf".into(),
            "application/pdf".into(),
        );

        assert!(task.units() > 0, "the failure is surfaced as a message");
        assert!(crate::platform::pending_save_for_test().is_none());
    }

    #[test]
    fn a_cancelled_picker_drops_the_pending_save_without_writing() {
        let _guard = DISPATCH_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::platform::clear_pending_save_for_test();
        let picker = picker();
        let _ = open_attachment_save_dialog(
            picker.clone(),
            MessageId("m1".into()),
            "part-1".into(),
            "report.pdf".into(),
            "application/pdf".into(),
        );
        let (request, _) = crate::platform::pending_save_for_test().expect("pending save");

        let task = attachment_save_picked(Some(picker), request, None, None);

        assert_eq!(task.units(), 0, "a cancel writes nothing");
        assert!(crate::platform::pending_save_for_test().is_none());
    }

    #[test]
    fn a_result_for_a_superseded_request_is_dropped_but_keeps_the_current_one() {
        let _guard = DISPATCH_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::platform::clear_pending_save_for_test();
        let picker = picker();
        let _ = open_attachment_save_dialog(
            picker.clone(),
            MessageId("m1".into()),
            "part-1".into(),
            "first.pdf".into(),
            "application/pdf".into(),
        );
        let (stale, _) = crate::platform::pending_save_for_test().expect("first request");
        let _ = open_attachment_save_dialog(
            picker.clone(),
            MessageId("m1".into()),
            "part-1".into(),
            "second.pdf".into(),
            "application/pdf".into(),
        );
        let (current, _) = crate::platform::pending_save_for_test().expect("second request");
        assert_ne!(stale, current);

        let task = attachment_save_picked(
            Some(picker.clone()),
            stale,
            Some("content://old".into()),
            None,
        );
        assert_eq!(task.units(), 0, "the superseded result writes nothing");
        let (kept, pending) = crate::platform::pending_save_for_test().expect("kept request");
        assert_eq!(kept, current);
        assert!(
            matches!(pending, crate::platform::PendingSave::Single { filename, .. } if filename == "second.pdf")
        );

        let task =
            attachment_save_picked(Some(picker), current, Some("content://new".into()), None);
        assert!(task.units() > 0, "the current request's result saves");
        assert!(crate::platform::pending_save_for_test().is_none());
    }

    #[test]
    fn a_picked_target_schedules_the_single_attachment_write() {
        let _guard = DISPATCH_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::platform::clear_pending_save_for_test();
        let picker = picker();
        let _ = open_attachment_save_dialog(
            picker.clone(),
            MessageId("m1".into()),
            "part-1".into(),
            "report.pdf".into(),
            "application/pdf".into(),
        );
        let (request, _) = crate::platform::pending_save_for_test().expect("pending save");

        let task =
            attachment_save_picked(Some(picker), request, Some("content://picked".into()), None);

        assert!(task.units() > 0, "the write rides a task");
        assert!(crate::platform::pending_save_for_test().is_none());
    }

    #[test]
    fn save_all_picked_schedules_every_attachment_of_the_open_message() {
        let _guard = DISPATCH_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::platform::clear_pending_save_for_test();
        let picker = std::sync::Arc::new(FakePicker::default());
        let task = open_save_all_tree_dialog(picker.clone());
        assert_eq!(task.units(), 0);
        let (request, pending) = crate::platform::pending_save_for_test().expect("pending save");
        assert_eq!(pending, crate::platform::PendingSave::All);
        assert_eq!(picker.calls(), vec![format!("tree {request}")]);

        let mut app = App::for_test();
        app.snapshot.revision = 1;
        app.snapshot.selected_conversation = Some(api::ConversationDetail {
            thread_id: ThreadId("t".into()),
            account_id: AccountId("acc".into()),
            subject: "Quarterly report".into(),
            messages: vec![message_summary(
                "m1",
                vec![AttachmentPart {
                    part_id: "part-1".into(),
                    filename: "report.pdf".into(),
                    content_type: "application/pdf".into(),
                    size: 17,
                    content_id: None,
                    disposition: pige_core::mail::AttachmentDisposition::Attachment,
                }],
            )],
        });
        let open = open_message_attachments(&app.snapshot);

        let task =
            attachment_save_picked(Some(picker), request, Some("content://tree".into()), open);

        assert!(task.units() > 0, "the batch write rides a task");
        assert!(crate::platform::pending_save_for_test().is_none());
    }

    #[test]
    fn save_all_picked_without_an_open_conversation_writes_nothing() {
        let _guard = DISPATCH_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::platform::clear_pending_save_for_test();
        let picker = picker();
        let _ = open_save_all_tree_dialog(picker.clone());
        let (request, _) = crate::platform::pending_save_for_test().expect("pending save");

        let task =
            attachment_save_picked(Some(picker), request, Some("content://tree".into()), None);

        assert_eq!(task.units(), 0, "nothing is saved without the parts");
        assert!(crate::platform::pending_save_for_test().is_none());
    }

    #[test]
    fn finished_android_saves_report_like_the_desktop_toasts() {
        let mut app = App::for_test();
        let _ = app.update(Message::AttachmentSavedToUri(Ok("report.pdf".into())));
        assert!(
            app.toast
                .current
                .as_ref()
                .unwrap()
                .1
                .contains("Saved report.pdf.")
        );

        let mut app = App::for_test();
        let _ = app.update(Message::AttachmentsSavedToTree(Ok(2)));
        assert!(
            app.toast
                .current
                .as_ref()
                .unwrap()
                .1
                .contains("Saved 2 files.")
        );

        let mut app = App::for_test();
        let _ = app.update(Message::AttachmentSavedToUri(Err("write failed".into())));
        assert_eq!(app.toast.current.as_ref().unwrap().1, "write failed");
    }

    #[test]
    fn delayed_loading_snapshot_cannot_replace_newer_selection_or_back() {
        let loading = |revision, thread: &str| ModelSnapshot {
            revision,
            selected_conversation: Some(api::ConversationDetail {
                thread_id: ThreadId(thread.into()),
                account_id: AccountId("acc".into()),
                subject: thread.into(),
                messages: vec![api::MessageSummary {
                    id: pige_core::mail::MessageId(thread.into()),
                    sender: "Ada".into(),
                    sender_email: "ada@example.com".into(),
                    to: "Me".into(),
                    date: 0,
                    snippet: String::new(),
                    flags: pige_core::mail::Flags::default(),
                    has_attachments: false,
                    attachments: vec![],
                    body: Some(api::MessageBody::Loading),
                    signature: pige_core::providers::SignatureStatus::NotApplicable,
                }],
            }),
            ..ModelSnapshot::default()
        };
        let mut app = App::for_test();
        let _ = app.update(Message::Snapshot(loading(2, "B")));
        let _ = app.update(Message::Snapshot(loading(1, "A")));
        assert_eq!(
            app.snapshot
                .selected_conversation
                .as_ref()
                .unwrap()
                .thread_id,
            ThreadId("B".into())
        );
        let _ = app.update(Message::Snapshot(ModelSnapshot {
            revision: 3,
            ..ModelSnapshot::default()
        }));
        let _ = app.update(Message::Snapshot(loading(2, "B")));
        assert!(app.snapshot.selected_conversation.is_none());
    }

    #[test]
    fn a_saved_account_closes_the_dialog_and_schedules_the_first_sync() {
        let mut app = App::for_test();
        app.accounts_open = true;
        app.accounts.start_new();
        let task = app.update(Message::AccountSaved(Ok(AccountSaveResult {
            snapshot: ModelSnapshot::default(),
            warning: None,
            account_id: AccountId("acc".into()),
        })));
        assert!(app.accounts.form.is_none());
        assert!(!app.accounts_open);
        assert!(task.units() > 0, "first sync is scheduled");
    }

    #[test]
    fn a_failed_first_sync_reports_a_toast_and_keeps_the_account() {
        let mut app = App::for_test();
        let before = app.snapshot.clone();
        let _ = app.update(Message::AccountSynced(
            AccountId("acc".into()),
            Err("offline".into()),
        ));
        assert_eq!(app.snapshot, before);
        assert!(
            app.toast
                .current
                .as_ref()
                .unwrap()
                .1
                .contains("First sync failed")
        );
    }

    #[test]
    fn a_rejected_account_keeps_the_dialog_open_for_editing() {
        let mut app = App::for_test();
        app.accounts_open = true;
        app.accounts.start_new();
        let _ = app.update(Message::AccountSaved(Err("bad credentials".into())));
        assert!(app.accounts.form.is_some());
        assert!(app.accounts_open);
    }

    #[test]
    fn list_row_proton_unlock_opens_the_form_before_the_challenge() {
        let mut app = App::for_test();
        app.accounts_open = true;
        let id = AccountId("proton-1".into());
        app.snapshot.accounts = vec![pige_core::api::AccountSummary {
            id: id.clone(),
            label: "Proton".into(),
            email: "alice@proton.me".into(),
            unread: 0,
            color: "#00897b".into(),
            learning_paused: false,
            contact_sources: Vec::new(),
            provider: PROTON_PROVIDER.into(),
            available: true,
            unavailable_reason: None,
        }];

        let _ = app.update(Message::ProtonAuth {
            account: Some(id.clone()),
            email: "alice@proton.me".into(),
            enable_contacts: false,
            resume: true,
        });

        let form = app
            .accounts
            .form
            .as_ref()
            .expect("the list-row reconnect must open the Proton pane");
        assert_eq!(form.method, crate::screens::accounts::AccountMethod::Proton);
        assert_eq!(form.editing, Some(id));
        assert!(form.busy);
    }

    #[test]
    fn successful_sync_applies_snapshot_and_schedules_separate_prefetch() {
        let mut app = App::for_test();
        let snapshot = ModelSnapshot {
            unified_inbox_unread: 7,
            ..ModelSnapshot::default()
        };
        let task = app.update(Message::Synced(Ok(snapshot)));
        assert_eq!(app.snapshot.unified_inbox_unread, 7);
        assert!(
            task.units() > 0,
            "prefetch is scheduled after applying mail"
        );
    }

    #[test]
    fn search_starts_hidden_and_closing_it_clears_the_query() {
        let mut app = App::for_test();
        assert!(!app.search_open);

        let _ = app.update(Message::OpenSearch);
        assert!(app.search_open);

        app.search = "invoice".into();
        let _ = app.update(Message::CloseSearch);
        assert!(!app.search_open);
        assert!(app.search.is_empty());
        assert!(app.search_results.is_empty());
    }

    #[test]
    fn back_closes_search_before_leaving_the_list() {
        let mut app = App::for_test();
        app.search_open = true;
        app.search = "invoice".into();

        let _ = app.update(Message::Back);
        assert!(!app.search_open);
        assert!(app.search.is_empty());
    }

    #[test]
    fn spin_tick_advances_and_wraps() {
        let mut app = App::for_test();
        app.spin_phase = u32::MAX;
        let _ = app.update(Message::Spin);
        assert_eq!(app.spin_phase, 0);
        let _ = app.update(Message::Spin);
        assert_eq!(app.spin_phase, 1);
    }

    #[test]
    fn prefetch_toggle_updates_settings() {
        let mut app = App::for_test();
        let _ = app.update(Message::SettingsPrefetchToggled(false));
        assert!(!app.settings.prefetch_bodies);
    }

    #[test]
    fn system_theme_maps_to_dark_light_and_ignores_none() {
        assert_eq!(system_theme_dark(iced::theme::Mode::Dark), Some(true));
        assert_eq!(system_theme_dark(iced::theme::Mode::Light), Some(false));
        // A platform that reports no preference must not override the user's.
        assert_eq!(system_theme_dark(iced::theme::Mode::None), None);
    }

    #[test]
    fn restore_asks_for_confirmation_before_replacing() {
        let mut app = App::for_test();
        app.restore_picker = Some(vec!["a.json".to_string()]);
        let _ = app.update(Message::RestoreChosen("a.json".to_string()));

        assert!(app.restore_picker.is_none(), "the picker closes");
        assert_eq!(
            app.restore_confirm.as_deref(),
            Some("a.json"),
            "the restore must wait for confirmation"
        );
    }

    #[test]
    fn cancelling_the_restore_confirmation_leaves_that_pending_name_off() {
        let mut app = App::for_test();
        app.restore_confirm = Some("a.json".to_string());
        let _ = app.update(Message::RestoreCancelled);
        assert!(app.restore_confirm.is_none());
    }

    #[test]
    fn factory_reset_requires_confirmation() {
        let mut app = App::for_test();
        let _ = app.update(Message::Advanced(
            crate::screens::advanced::Row::FactoryReset,
        ));
        assert!(app.confirm_reset, "the reset must wait for confirmation");
    }

    #[test]
    fn empty_backup_list_shows_a_toast_not_a_dialog() {
        let mut app = App::for_test();
        let _ = app.update(Message::BackupsListed(Ok(Vec::new())));
        assert!(app.restore_picker.is_none());
        assert_eq!(
            app.toast.current.as_ref().unwrap().1,
            crate::screens::advanced::NO_BACKUPS
        );
    }

    #[test]
    fn restore_success_applies_settings_and_snapshot_and_closes_the_picker() {
        let mut app = App::for_test();
        app.restore_picker = Some(vec!["a.json".to_string()]);
        let outcome = ConfigOutcome {
            snapshot: ModelSnapshot::default(),
            settings: Settings {
                notifications: false,
                ..Settings::default()
            },
            warnings: Vec::new(),
        };
        let _ = app.update(Message::RestoreDone("a.json".to_string(), Ok(outcome)));

        assert!(app.restore_picker.is_none());
        assert!(!app.settings.notifications, "restored settings must apply");
        assert!(app.toast.current.is_some(), "restore reports via toast");
    }

    #[test]
    fn scrolling_reveals_the_scrollbar_then_it_hides_after_the_idle_pause() {
        let idle = || std::time::Instant::now() - crate::app::SCROLLBAR_IDLE;
        let mut app = App::for_test();
        assert!(!app.scrollbars_visible());

        let _ = app.update(Message::Scrolled(120.0));
        assert!(app.scrollbars_visible(), "a real scroll shows the bar");

        // Repeating the same offset is a layout pass, not a scroll.
        app.scroll_last = Some(idle());
        let _ = app.update(Message::Scrolled(120.0));
        assert!(
            !app.scrollbars_visible(),
            "an unchanged offset must not revive the bar"
        );

        // A new offset revives it, and the idle tick clears it again.
        let _ = app.update(Message::Scrolled(240.0));
        assert!(app.scrollbars_visible());
        app.scroll_last = Some(idle());
        let _ = app.update(Message::ScrollTick);
        assert!(!app.scrollbars_visible(), "the idle tick hides the bar");
    }

    #[test]
    fn scrolling_the_inbox_list_moves_the_app_bar_and_shows_the_scrollbar() {
        let now = std::time::Instant::now();
        let mut app = App::for_test();
        app.settings.collapse_app_bar = true;

        let _ = app.update(Message::ListScrolled(40.0));
        assert_eq!(app.list_bar.hidden(now), 40.0, "the bar follows the list");
        assert!(app.scrollbars_visible(), "list scrolling still counts");

        let _ = app.update(Message::ListScrolled(20.0));
        assert!(app.list_bar.animating(), "scrolling back up reveals it");
    }

    #[test]
    fn with_the_setting_off_the_app_bar_stays_put_but_the_scrollbar_still_shows() {
        let now = std::time::Instant::now();
        let mut app = App::for_test();
        app.settings.collapse_app_bar = false;
        let _ = app.update(Message::ListScrolled(80.0));
        assert_eq!(app.list_bar.hidden(now), 0.0);
        assert!(app.scrollbars_visible());
    }

    #[test]
    fn turning_the_setting_off_brings_a_hidden_bar_back() {
        let now = std::time::Instant::now();
        let mut app = App::for_test();
        app.settings.collapse_app_bar = true;
        let _ = app.update(Message::ListScrolled(80.0));
        let _ = app.update(Message::SettingsCollapseBarToggled(false));
        assert!(!app.settings.collapse_app_bar);
        assert_eq!(app.list_bar.hidden(now), 0.0);
    }

    #[test]
    fn scrolling_an_open_message_moves_only_its_own_header_bar() {
        let now = std::time::Instant::now();
        let mut app = App::for_test();
        app.settings.collapse_app_bar = true;

        let _ = app.update(Message::ReaderScrolled(30.0));
        assert_eq!(app.reader_bar.hidden(now), 30.0);
        assert_eq!(app.list_bar.hidden(now), 0.0, "the inbox bar is separate");

        let _ = app.update(Message::ReaderScrolled(10.0));
        assert!(app.reader_bar.animating(), "scrolling up brings it back");
    }

    #[test]
    fn opening_another_message_shows_its_header_bar() {
        let now = std::time::Instant::now();
        let mut app = App::for_test();
        app.settings.collapse_app_bar = true;
        let _ = app.update(Message::ReaderScrolled(200.0));
        let _ = app.update(Message::OpenConversation(ThreadId("t".into())));
        assert_eq!(app.reader_bar.hidden(now), 0.0);
    }

    #[test]
    fn other_scrollers_leave_the_inbox_app_bar_alone() {
        let now = std::time::Instant::now();
        let mut app = App::for_test();
        app.settings.collapse_app_bar = true;
        let _ = app.update(Message::Scrolled(300.0));
        assert_eq!(app.list_bar.hidden(now), 0.0);
    }

    #[test]
    fn back_closes_the_reader_overflow_menu_before_the_conversation() {
        let mut app = App::for_test();
        app.reader_menu_open = true;
        let _ = app.update(Message::Back);
        assert!(!app.reader_menu_open);
    }

    #[test]
    fn junk_folder_resolves_the_accounts_spam_folder() {
        use pige_core::api::{AccountSection, FolderSummary};

        let mut app = App::for_test();
        let account = AccountId("acc".into());
        app.snapshot.sections = vec![AccountSection {
            account_id: account.clone(),
            label: "A".into(),
            email: "a@example.com".into(),
            unread: 0,
            capabilities: Default::default(),
            folders: vec![
                FolderSummary {
                    id: FolderId("inbox".into()),
                    name: "Inbox".into(),
                    kind: FolderKind::Inbox,
                    unread: 0,
                    recent: true,
                },
                FolderSummary {
                    id: FolderId("junk".into()),
                    name: "Spam".into(),
                    kind: FolderKind::Junk,
                    unread: 0,
                    recent: true,
                },
            ],
        }];
        assert_eq!(app.junk_folder(&account), Some(FolderId("junk".into())));
        assert_eq!(app.junk_folder(&AccountId("other".into())), None);
    }

    /// A reply prefill as the API would deliver it, with no draft id.
    fn reply_seed() -> ComposeSeed {
        ComposeSeed {
            id: None,
            message: pige_core::send::OutgoingMessage {
                account_id: AccountId("acc".into()),
                to: vec![pige_core::mail::Address::new(None, "ada@example.com")],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: "Re: Notes".into(),
                body: "A reply body.".into(),
                in_reply_to: Some("<original@example>".into()),
                references: vec!["<original@example>".into()],
            },
        }
    }

    #[test]
    fn reply_from_the_reader_returns_to_the_reader_on_close() {
        let mut app = App::for_test();
        app.snapshot.selected_conversation = Some(api::ConversationDetail {
            thread_id: ThreadId("t".into()),
            account_id: AccountId("acc".into()),
            subject: "Notes".into(),
            messages: vec![message_summary("m1", Vec::new())],
        });

        let _ = app.update(Message::ComposeLoaded(
            ComposeOrigin::Reader,
            Ok(reply_seed()),
        ));
        assert_eq!(
            app.compose_origin,
            Some(ComposeOrigin::Reader),
            "a reply opened from the reader records the reader as its origin"
        );

        // Closing keeps the surface up while the prefill saves as a draft.
        let task = app.update(Message::ComposeClose);
        assert!(app.compose.is_some(), "the save is in flight");
        assert!(
            task.units() > 0,
            "closing a non-empty form schedules a save"
        );

        let _ = app.update(Message::ComposeSaved(Ok(pige_core::send::OutboxId(
            "d1".into(),
        ))));
        assert!(app.compose.is_none());
        assert_eq!(app.compose_origin, None);
        assert!(
            app.snapshot.selected_conversation.is_some(),
            "closing a reply must keep the reader open"
        );
    }

    /// A saved draft as the API would deliver it, with its outbox id.
    fn draft_seed() -> ComposeSeed {
        ComposeSeed {
            id: Some(pige_core::send::OutboxId("d1".into())),
            message: pige_core::send::OutgoingMessage {
                account_id: AccountId("acc".into()),
                to: vec![pige_core::mail::Address::new(None, "ada@example.com")],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: "Notes".into(),
                body: String::new(),
                in_reply_to: None,
                references: Vec::new(),
            },
        }
    }

    #[test]
    fn a_draft_opened_from_the_list_returns_to_the_list_on_close() {
        let mut app = App::for_test();

        let _ = app.update(Message::ComposeLoaded(
            ComposeOrigin::List,
            Ok(draft_seed()),
        ));
        assert!(app.compose.is_some());
        assert_eq!(
            app.compose_origin,
            Some(ComposeOrigin::List),
            "a draft opened from the list records the list as its origin"
        );

        // Closing keeps the surface up while the edit saves back to the draft.
        if let Some(compose) = app.compose.as_mut() {
            compose.subject.push_str(" (edited)");
        }
        let task = app.update(Message::ComposeClose);
        assert!(app.compose.is_some(), "the save is in flight");
        assert!(
            task.units() > 0,
            "closing a non-empty form schedules a save"
        );

        let _ = app.update(Message::ComposeSaved(Ok(pige_core::send::OutboxId(
            "d1".into(),
        ))));
        assert!(app.compose.is_none());
        assert_eq!(app.compose_origin, None);
        assert!(
            app.snapshot.selected_conversation.is_none(),
            "closing a draft must return to the list, not the reader"
        );
    }

    #[test]
    fn closing_an_unedited_draft_does_not_save_it_again() {
        let mut app = App::for_test();
        let _ = app.update(Message::ComposeLoaded(
            ComposeOrigin::List,
            Ok(draft_seed()),
        ));
        let task = app.update(Message::ComposeClose);
        assert!(app.compose.is_none(), "an untouched draft just closes");
        assert_eq!(task.units(), 0, "and nothing is saved");
    }

    #[test]
    fn a_new_compose_opens_from_the_list() {
        let mut app = App::for_test();
        app.selected_account = Some(AccountId("acc".into()));

        let _ = app.update(Message::Compose);
        assert!(app.compose.is_some(), "an account exists to compose from");
        assert_eq!(
            app.compose_origin,
            Some(ComposeOrigin::List),
            "new mail opens from the list"
        );
    }

    #[test]
    fn the_compose_back_action_closes_like_close() {
        let mut app = App::for_test();
        app.selected_account = Some(AccountId("acc".into()));
        let _ = app.update(Message::Compose);
        assert!(app.compose.is_some());

        // An empty form closes immediately, exactly like the close action.
        let task = app.update(Message::ComposeBack);
        assert!(app.compose.is_none());
        assert_eq!(app.compose_origin, None);
        assert_eq!(task.units(), 0, "an empty form discards without saving");
    }

    #[test]
    fn closing_a_compose_with_content_auto_saves_it() {
        let mut app = App::for_test();
        app.selected_account = Some(AccountId("acc".into()));
        let _ = app.update(Message::Compose);
        let _ = app.update(Message::ComposeField(
            crate::screens::compose::ComposeField::Subject,
            "Hello".into(),
        ));

        let task = app.update(Message::ComposeClose);
        assert!(
            app.compose.as_ref().is_some_and(|compose| compose.busy),
            "the surface stays open while the draft saves"
        );
        assert!(task.units() > 0, "the save rides a task");

        let _ = app.update(Message::ComposeSaved(Ok(pige_core::send::OutboxId(
            "d1".into(),
        ))));
        assert!(app.compose.is_none());
        assert!(
            app.toast
                .current
                .as_ref()
                .is_some_and(|(_, message)| message == "Draft saved."),
            "the shared toast reports the save"
        );
    }

    #[test]
    fn closing_an_empty_compose_discards_it_immediately() {
        let mut app = App::for_test();
        app.selected_account = Some(AccountId("acc".into()));
        let _ = app.update(Message::Compose);

        let task = app.update(Message::ComposeClose);
        assert!(app.compose.is_none());
        assert_eq!(task.units(), 0, "an empty form discards without saving");
    }

    #[test]
    fn save_all_collects_every_attachment_descriptor_of_the_open_message() {
        let part = |part_id: &str, filename: &str| pige_core::mail::AttachmentPart {
            part_id: part_id.into(),
            filename: filename.into(),
            content_type: "application/pdf".into(),
            size: 3,
            content_id: None,
            disposition: pige_core::mail::AttachmentDisposition::Attachment,
        };
        let snapshot = ModelSnapshot {
            selected_conversation: Some(api::ConversationDetail {
                thread_id: ThreadId("t".into()),
                account_id: AccountId("acc".into()),
                subject: "s".into(),
                messages: vec![api::MessageSummary {
                    id: pige_core::mail::MessageId("m".into()),
                    sender: "Ada".into(),
                    sender_email: "ada@example.com".into(),
                    to: "Me".into(),
                    date: 0,
                    snippet: String::new(),
                    flags: pige_core::mail::Flags::default(),
                    has_attachments: true,
                    attachments: vec![part("1", "a.pdf"), part("2", "b.pdf")],
                    body: None,
                    signature: pige_core::providers::SignatureStatus::NotApplicable,
                }],
            }),
            ..ModelSnapshot::default()
        };

        let (message, parts) =
            open_message_attachments(&snapshot).expect("the open message's descriptors");
        assert_eq!(message, pige_core::mail::MessageId("m".into()));
        assert_eq!(parts, vec![part("1", "a.pdf"), part("2", "b.pdf")]);

        // No open conversation: Save all has nothing to act on.
        assert!(open_message_attachments(&ModelSnapshot::default()).is_none());
    }

    /// The api is process-global; api tests take this lock so parallel tests
    /// cannot supersede each other's initialization.
    static API_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn the_divider_drag_clamps_to_keep_both_panes_usable() {
        let mut app = App::for_test();
        app.size = iced::Size::new(900.0, 500.0);
        app.compose = Some(ComposeState::new(AccountId("acc".into())));
        // The first move seeds the anchor; the next applies its delta.
        let _ = app.update(Message::ComposeDividerGrabbed);
        let _ = app.update(Message::ComposeDividerDragged { y: 250.0 });
        // Drag far past the bottom (y grows downward): the composer shrinks
        // to its minimum, the reader takes the rest.
        let _ = app.update(Message::ComposeDividerDragged { y: 10_000.0 });
        let pane = app.reader_pane_height();
        assert!((app.compose_split * pane - COMPOSER_MIN_HEIGHT).abs() < 0.5);
        // Drag far past the top: the reader keeps its minimum, the composer
        // takes the rest.
        let _ = app.update(Message::ComposeDividerDragged { y: -10_000.0 });
        assert!((app.compose_split * pane - (pane - READER_MIN_HEIGHT)).abs() < 0.5);
        // Still grabbed: the move is clamped back to the composer minimum
        // (the genuine hover-inertness pin is the released pair below).
        let _ = app.update(Message::ComposeDividerDragged { y: 5.0 });
        assert!((app.compose_split * pane - COMPOSER_MIN_HEIGHT).abs() < 0.5);
        // A grab without a move, then release: later events are inert.
        let _ = app.update(Message::ComposeDividerGrabbed);
        let _ = app.update(Message::ComposeDividerReleased);
        let before = app.compose_split;
        let _ = app.update(Message::ComposeDividerDragged { y: 5.0 });
        assert_eq!(
            app.compose_split, before,
            "dragging while released does nothing"
        );
        // A pane too short for both minima (200 < 160 + 120): the composer's
        // minimum wins, and the clamp never divides by zero or panics.
        let mut tiny = App::for_test();
        tiny.size = iced::Size::new(900.0, 200.0);
        tiny.compose = Some(ComposeState::new(AccountId("acc".into())));
        let _ = tiny.update(Message::ComposeDividerGrabbed);
        let _ = tiny.update(Message::ComposeDividerDragged { y: 100.0 });
        let _ = tiny.update(Message::ComposeDividerDragged { y: 190.0 });
        let pane = tiny.reader_pane_height();
        assert!((tiny.compose_split * pane - COMPOSER_MIN_HEIGHT).abs() < 0.5);
    }

    #[test]
    fn a_new_or_reopened_compose_starts_expanded() {
        let mut app = App::for_test();
        app.compose = Some(ComposeState::new(AccountId("acc".into())));
        let _ = app.update(Message::ComposeCollapseToggled);
        assert!(app.compose_collapsed);
        // An empty form closes immediately (a non-empty one waits for its
        // save); Back exercises the close path either way.
        let compose = app.compose.as_mut().unwrap();
        compose.to.clear();
        compose.cc.clear();
        compose.bcc.clear();
        compose.subject.clear();
        compose.body = iced::widget::text_editor::Content::new();
        let _ = app.update(Message::ComposeBack);
        assert!(app.compose.is_none());
        let _ = app.update(Message::ComposeLoaded(
            ComposeOrigin::List,
            Ok(ComposeSeed {
                id: None,
                message: draft_message(AccountId("acc".into())),
            }),
        ));
        assert!(app.compose.is_some());
        assert!(!app.compose_collapsed, "a fresh compose starts expanded");
    }

    /// A conversation snapshot the docked-flow tests can select.
    fn docked_conversation() -> pige_core::api::ConversationDetail {
        use pige_core::api::ConversationDetail;
        use pige_core::mail::ThreadId;
        ConversationDetail {
            thread_id: ThreadId("t".into()),
            account_id: AccountId("acc".into()),
            subject: "s".into(),
            messages: Vec::new(),
        }
    }

    #[test]
    fn a_dismissed_drag_does_not_leak_into_the_next_compose() {
        let mut app = App::for_test();
        app.compose = Some(ComposeState::new(AccountId("acc".into())));
        let _ = app.update(Message::ComposeDividerGrabbed);
        let _ = app.update(Message::ComposeDividerDragged { y: 250.0 });
        // Dismiss mid-drag: an empty form closes immediately.
        let _ = app.update(Message::ComposeBack);
        assert!(app.compose.is_none());
        let _ = app.update(Message::ComposeLoaded(
            ComposeOrigin::List,
            Ok(ComposeSeed {
                id: None,
                message: draft_message(AccountId("acc".into())),
            }),
        ));
        assert!(
            !app.compose_dragging,
            "a stuck drag must not survive dismissal"
        );
        // Plain mouse movement over the column (no grab) never resizes.
        let split = app.compose_split;
        let _ = app.update(Message::ComposeDividerDragged { y: 300.0 });
        let _ = app.update(Message::ComposeDividerDragged { y: 350.0 });
        assert_eq!(app.compose_split, split, "hover without a grab is inert");
    }

    #[test]
    fn a_new_compose_from_the_app_bar_starts_expanded() {
        let mut app = App::for_test();
        app.selected_account = Some(AccountId("acc".into()));
        let _ = app.update(Message::Compose);
        let _ = app.update(Message::ComposeCollapseToggled);
        assert!(app.compose_collapsed);
        // Compose again from the app bar: a fresh draft must not hide in a
        // collapsed bar.
        let _ = app.update(Message::Compose);
        assert!(app.compose.is_some());
        assert!(
            !app.compose_collapsed,
            "the replaced compose's collapsed state is not inherited"
        );
    }

    #[test]
    fn sending_while_docked_keeps_the_reader_open() {
        let mut app = App::for_test();
        app.snapshot.selected_conversation = Some(docked_conversation());
        app.compose = Some(ComposeState::new(AccountId("acc".into())));
        assert!(app.compose_is_docked(Breakpoint::Expanded));

        // The send result carries the API's snapshot, which still names the
        // open conversation (sending never touches the selection): the
        // reader above must survive the composer's dismissal.
        let outcome = pige_core::api::SendOutcome {
            snapshot: app.snapshot.clone(),
            queued: false,
        };
        let _ = app.update(Message::ComposeSent(Ok(outcome)));

        assert!(app.compose.is_none(), "the composer is dismissed");
        assert!(
            app.snapshot.selected_conversation.is_some(),
            "the reader above stays open"
        );
        assert!(
            !app.compose_is_docked(Breakpoint::Expanded),
            "no composer, no dock"
        );
    }

    #[tokio::test]
    async fn reader_back_while_docked_returns_to_a_full_pane_composer() {
        let _guard = API_LOCK.lock().await;
        let _harness = ApiHarness::new();
        let mut app = App::for_test();
        app.snapshot.unified_selected = true;
        app.snapshot.selected_conversation = Some(docked_conversation());
        app.compose = Some(ComposeState::new(AccountId("acc".into())));
        assert!(app.compose_is_docked(Breakpoint::Expanded));

        let task = app.update(Message::ConversationBack);
        drive(&mut app, task).await;

        assert!(
            app.snapshot.selected_conversation.is_none(),
            "the reader closed"
        );
        assert!(
            app.compose.is_some(),
            "the draft survives the reader closing"
        );
        assert!(
            !app.compose_is_docked(Breakpoint::Expanded),
            "without a conversation the composer is a full pane again"
        );
    }

    #[tokio::test]
    async fn back_while_docked_closes_with_autosave() {
        let _guard = API_LOCK.lock().await;
        let harness = ApiHarness::new();
        let account = harness.add_account().await;
        let mut app = App::for_test();
        app.snapshot.selected_conversation = Some(docked_conversation());
        let _ = app.update(Message::ComposeLoaded(
            ComposeOrigin::Reader,
            Ok(ComposeSeed {
                id: None,
                message: draft_message(account),
            }),
        ));
        assert!(app.compose_is_docked(Breakpoint::Expanded));

        // Back from the docked composer goes through the same close path:
        // the typed text is saved, the reader above stays.
        let task = app.update(Message::Back);
        drive(&mut app, task).await;

        assert!(app.compose.is_none());
        assert!(
            app.snapshot.selected_conversation.is_some(),
            "Back closed the composer, not the reader"
        );
        assert!(
            !api::list_drafts().unwrap().is_empty(),
            "the typed text was auto-saved as a draft"
        );
    }

    /// Run a task exactly as the iced runtime would, feeding every output
    /// message back through `update`.
    async fn drive(app: &mut App, task: Task<Message>) {
        use futures::StreamExt;
        use iced_runtime::task::into_stream;
        let Some(stream) = into_stream(task) else {
            return;
        };
        futures::pin_mut!(stream);
        while let Some(action) = stream.next().await {
            if let iced_runtime::Action::Output(message) = action {
                let _ = app.update(message);
            }
        }
    }

    /// An initialized api against fake transports, mirroring the harness the
    /// `pige_core` outbox tests use.
    struct ApiHarness {
        dir: tempfile::TempDir,
    }

    impl ApiHarness {
        fn new() -> Self {
            use pige_core::platform::fake::{
                FakeBackupStore, FakeCredentials, FakeNotifier, FakeOpener, FakeTransportFactory,
            };
            let dir = tempfile::TempDir::new().unwrap();
            let credentials = std::sync::Arc::new(FakeCredentials::default());
            let factory = std::sync::Arc::new(FakeTransportFactory::default());
            api::reset_for_tests();
            api::init(api::Config {
                data_dir: dir.path().join("data"),
                cache_dir: dir.path().join("cache"),
                config_dir: dir.path().join("config"),
                providers: std::sync::Arc::new(pige_core::providers::imap::imap_registry(
                    factory.clone(),
                    credentials.clone(),
                )),
                credentials,
                notifier: std::sync::Arc::new(FakeNotifier::default()),
                opener: std::sync::Arc::new(FakeOpener::default()),
                transport: factory.clone(),
                backups: std::sync::Arc::new(FakeBackupStore::new()),
                auth: None,
            })
            .unwrap();
            Self { dir }
        }

        async fn add_account(&self) -> pige_core::account::AccountId {
            let snapshot = api::add_account(AccountInput {
                label: "Personal".to_string(),
                email: "ada@example.com".to_string(),
                display_name: "Ada Lovelace".to_string(),
                username: "ada@example.com".to_string(),
                password: "secret".to_string(),
                imap: pige_core::ServerConfig {
                    host: "imap.example.com".to_string(),
                    port: 993,
                    security: pige_core::Security::Tls,
                },
                smtp: pige_core::ServerConfig {
                    host: "smtp.example.com".to_string(),
                    port: 465,
                    security: pige_core::Security::Tls,
                },
            })
            .await
            .unwrap();
            snapshot.accounts[0].id.clone()
        }
    }

    fn draft_message(account: pige_core::account::AccountId) -> pige_core::send::OutgoingMessage {
        pige_core::send::OutgoingMessage {
            account_id: account,
            to: vec![pige_core::mail::Address::new(None, "charles@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "A saved draft".to_string(),
            body: "Body of the draft.".to_string(),
            in_reply_to: None,
            references: Vec::new(),
        }
    }

    #[tokio::test]
    async fn sending_a_draft_from_the_composer_sends_the_draft_row_in_place() {
        let _guard = API_LOCK.lock().await;
        let harness = ApiHarness::new();
        let account = harness.add_account().await;
        let draft_id = api::save_draft(draft_message(account.clone())).unwrap();

        let mut app = App::for_test();
        let entry = api::draft(&draft_id).unwrap().expect("the saved draft");
        let _ = app.update(Message::ComposeLoaded(
            ComposeOrigin::List,
            Ok(ComposeSeed {
                id: Some(entry.id),
                message: entry.message,
            }),
        ));
        assert!(app.compose.is_some());

        // Send from the open composer and run the task the runtime would run.
        let task = app.update(Message::ComposeSend);
        drive(&mut app, task).await;

        // The draft row itself became the submission: it left the Drafts
        // list, and no second row was created for the same message.
        assert!(
            api::list_drafts().unwrap().is_empty(),
            "sending a draft must send the draft row in place, not leave it behind"
        );
        let store = pige_core::Store::open(harness.dir.path().join("data").join(api::DB_FILE_NAME))
            .unwrap();
        store.migrate().unwrap();
        let entry = store
            .outbox_entry(&draft_id)
            .unwrap()
            .expect("the draft row survives as the submission");
        assert_ne!(
            entry.state,
            pige_core::send::SubmissionState::Draft,
            "the row must have left the draft state: {:?}",
            entry.state
        );
        assert!(app.compose.is_none(), "the composer closes after the send");
    }
}

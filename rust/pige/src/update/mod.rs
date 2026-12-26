//! The Elm update loop: turn messages into state changes and API tasks.

mod accounts;
mod attachments;
mod compose;
mod list;
mod reader;
mod settings;
mod shell;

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
use crate::dialogs::{attach_files_dialog, save_all_folder_dialog, save_attachment_dialog};
#[cfg(test)]
use crate::dialogs::{open_attachment_save_dialog, open_save_all_tree_dialog};
use crate::layout::Breakpoint;
use crate::message::{AccountSaveResult, Message};
use crate::overlay::{Overlay, OverlayKind};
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

    /// Layout-only notifications repeat the last offset; only a real change
    /// counts as scrolling and reveals the scrollbars.
    fn note_scroll(&mut self, offset: f32) {
        if (offset - self.scroll.offset).abs() > f32::EPSILON {
            self.scroll.offset = offset;
            self.scroll.last = Some(std::time::Instant::now());
        }
    }

    pub(crate) fn update(&mut self, message: Message) -> Task<Message> {
        // Animation and scroll ticks cannot change which page the reader
        // needs; skipping them keeps 60 Hz frames off this path.
        let may_change_page = !matches!(
            message,
            Message::BarTick
                | Message::ScrollTick
                | Message::Scrolled(_)
                | Message::ListScrolled(_)
                | Message::ReaderScrolled(_)
        );
        let task = self.update_inner(message);
        if !may_change_page {
            return task;
        }
        // Any change (selection, body arrival, resize, settings) may call
        // for a different rendered HTML page.
        let render = self.ensure_html_render();
        Task::batch([task, render])
    }

    fn update_inner(&mut self, message: Message) -> Task<Message> {
        match domain(&message) {
            Domain::Shell => self.update_shell(message),
            Domain::List => self.update_list(message),
            Domain::Reader => self.update_reader(message),
            Domain::Attachments => self.update_attachments(message),
            Domain::Accounts => self.update_accounts(message),
            Domain::Compose => self.update_compose(message),
            Domain::Settings => self.update_settings(message),
        }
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
        // A forward carries the original's files. Their descriptors come from
        // the open message; the bytes are read through the attachment cache.
        let forwarded = match kind {
            ReplyKind::Forward => open_message_attachments(&self.snapshot),
            _ => None,
        };
        Task::perform(
            async move {
                let message = match kind {
                    ReplyKind::Reply => api::compose_reply(&thread_id),
                    ReplyKind::ReplyAll => api::compose_reply_all(&thread_id),
                    ReplyKind::Forward => api::compose_forward(&thread_id),
                }?;
                let (attachments, notice) = match forwarded {
                    Some((source, parts)) => {
                        match api::forward_attachments(&source, &parts).await {
                            Ok(attachments) => (attachments, None),
                            Err(error) => (
                                Vec::new(),
                                Some(format!(
                                    "The original's attachments could not be added: {error}"
                                )),
                            ),
                        }
                    }
                    None => (Vec::new(), None),
                };
                Ok::<_, String>(ComposeSeed {
                    id: None,
                    message,
                    attachments,
                    notice,
                })
            },
            |result| Message::ComposeLoaded(ComposeOrigin::Reader, result),
        )
    }

    /// Remove the compose surface and forget where it was opened from.
    /// Returns the removed state so callers can read it before it is gone.
    fn dismiss_compose(&mut self) -> Option<ComposeState> {
        self.compose_origin = None;
        self.dock.collapsed = false;
        self.dock.dragging = false;
        self.dock.drag_y = None;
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
        let attachments = compose.attachments.clone();
        match outgoing {
            Ok(message) => {
                if let Some(compose) = self.compose.as_mut() {
                    compose.busy = true;
                    compose.notice = None;
                }
                match id {
                    Some(id) => Task::perform(
                        async move {
                            api::update_draft(&id, message, attachments)?;
                            Ok(id)
                        },
                        Message::ComposeSaved,
                    ),
                    None => Task::perform(
                        async move { api::save_draft(message, attachments) },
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
        Subscription::batch([
            window::resize_events().map(|(_, size)| Message::Resized(size)),
            // Files dropped on the window attach to the open composer.
            iced::event::listen_with(|event, _status, _window| match event {
                iced::Event::Window(window::Event::FileDropped(path)) => {
                    Some(Message::ComposeFilesPicked(vec![path]))
                }
                _ => None,
            }),
            // One keyboard listener: Escape and the Android Back gesture
            // (`BrowserBack`) close the innermost surface; everything else is
            // a shortcut.
            iced::keyboard::listen().filter_map(|event| match event {
                iced::keyboard::Event::KeyPressed {
                    key:
                        iced::keyboard::Key::Named(
                            iced::keyboard::key::Named::Escape
                            | iced::keyboard::key::Named::BrowserBack,
                        ),
                    ..
                } => Some(Message::Back),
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
            // One step per display frame while the app bar slides back in.
            if self.list_bar.animating() || self.reader_bar.animating() {
                window::frames().map(|_| Message::BarTick)
            } else {
                Subscription::none()
            },
            // Only poll for the scrollbar fade while a scroll is still recent.
            if self.scroll.last.is_some() {
                iced::time::every(Duration::from_millis(100)).map(|_| Message::ScrollTick)
            } else {
                Subscription::none()
            },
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

/// One message's attachment descriptors in the open conversation, for that
/// message's own Save all.
fn message_attachments(
    snapshot: &ModelSnapshot,
    message: &MessageId,
) -> Option<Vec<AttachmentPart>> {
    let detail = snapshot.selected_conversation.as_ref()?;
    let found = detail
        .messages
        .iter()
        .find(|candidate| &candidate.id == message)?;
    (!found.attachments.is_empty()).then(|| found.attachments.clone())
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
        crate::platform::PendingSave::All { .. } => {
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

/// Build a snapshot on a blocking thread: it takes the state mutex and runs
/// SQLite, which must not stall the async executor that also drives the UI.
async fn snapshot_blocking() -> ModelSnapshot {
    tokio::task::spawn_blocking(api::snapshot)
        .await
        .unwrap_or_else(|_| api::snapshot())
}

/// A burst of core events (a sync emits many) is folded into one snapshot:
/// after the first model-changing event, wait a short beat and drain the rest.
const EVENT_COALESCE: Duration = Duration::from_millis(40);

fn core_events() -> impl iced::futures::Stream<Item = Message> {
    use iced::futures::SinkExt;

    iced::stream::channel::<Message>(
        64,
        |mut output: iced::futures::channel::mpsc::Sender<Message>| async move {
            let mut events = api::subscribe();
            // Events that are not model changes are forwarded immediately.
            let mut want_snapshot = false;
            loop {
                let mut forward: Option<Message> = None;
                match events.recv().await {
                    Ok(api::CoreEvent::Error(error)) => forward = Some(Message::Error(error)),
                    Ok(api::CoreEvent::BackPressed) => forward = Some(Message::Back),
                    Ok(api::CoreEvent::AttachmentDestinationPicked { request, uri }) => {
                        forward = Some(Message::AttachmentDestinationPicked { request, uri });
                    }
                    Ok(_) => want_snapshot = true,
                    Err(RecvError::Lagged(skipped)) => {
                        log::warn!("ui fell {skipped} core events behind; refreshing snapshot");
                        want_snapshot = true;
                    }
                    Err(RecvError::Closed) => break,
                }
                if let Some(message) = forward
                    && output.send(message).await.is_err()
                {
                    break;
                }
                if !want_snapshot {
                    continue;
                }
                // Coalesce: keep draining until the channel is quiet. Plain
                // events join the batch; actionable ones are forwarded as they come.
                let mut closed = false;
                loop {
                    match tokio::time::timeout(EVENT_COALESCE, events.recv()).await {
                        Err(_) => break,
                        Ok(Ok(api::CoreEvent::Error(error))) => {
                            if output.send(Message::Error(error)).await.is_err() {
                                return;
                            }
                        }
                        Ok(Ok(api::CoreEvent::BackPressed)) => {
                            if output.send(Message::Back).await.is_err() {
                                return;
                            }
                        }
                        Ok(Ok(api::CoreEvent::AttachmentDestinationPicked { request, uri })) => {
                            let message = Message::AttachmentDestinationPicked { request, uri };
                            if output.send(message).await.is_err() {
                                return;
                            }
                        }
                        Ok(Ok(_)) | Ok(Err(RecvError::Lagged(_))) => {}
                        Ok(Err(RecvError::Closed)) => {
                            closed = true;
                            break;
                        }
                    }
                }
                want_snapshot = false;
                if output
                    .send(Message::Snapshot(snapshot_blocking().await))
                    .await
                    .is_err()
                    || closed
                {
                    break;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Domain {
    Shell,
    List,
    Accounts,
    Reader,
    Attachments,
    Compose,
    Settings,
}

/// Which handler module owns a message. Exhaustive on purpose: adding a
/// `Message` variant fails to compile until it is given a domain.
fn domain(message: &Message) -> Domain {
    match message {
        Message::Snapshot(..)
        | Message::Resized(..)
        | Message::Insets(..)
        | Message::Tick
        | Message::Scrolled(..)
        | Message::ScrollTick
        | Message::ListScrolled(..)
        | Message::ReaderScrolled(..)
        | Message::BarTick
        | Message::ToggleDrawer
        | Message::CloseDrawer
        | Message::Back
        | Message::WindowScale(..)
        | Message::Shortcut(..)
        | Message::SystemTheme(..)
        | Message::SystemScale(..)
        | Message::Error(..)
        | Message::Toast(..)
        | Message::ToastExpired(..)
        | Message::Noop => Domain::Shell,
        Message::SelectAllInboxes
        | Message::SelectFolder(..)
        | Message::ToggleAccount(..)
        | Message::ToggleMoreFolders(..)
        | Message::LoadOlder
        | Message::SyncNow
        | Message::AutoSync
        | Message::AutoSynced(..)
        | Message::Synced(..)
        | Message::Refresh
        | Message::OpenSearch
        | Message::CloseSearch
        | Message::SearchChanged(..)
        | Message::SearchScopeChanged(..)
        | Message::SearchResults { .. }
        | Message::MarkAllRead => Domain::List,
        Message::AccountSynced(..)
        | Message::OpenAccounts
        | Message::CloseAccounts
        | Message::AccountNew
        | Message::AccountEdit(..)
        | Message::AccountLoaded(..)
        | Message::AccountCancel
        | Message::AccountFieldChanged(..)
        | Message::AccountMethodChanged(..)
        | Message::AccountGoogleContactsToggled(..)
        | Message::GoogleAuth { .. }
        | Message::GoogleContactsToggle(..)
        | Message::GoogleAuthFinished(..)
        | Message::ProtonAuth { .. }
        | Message::ProtonAuthProgress(..)
        | Message::ProtonAnswerChanged(..)
        | Message::ProtonAuthSubmit
        | Message::ProtonAuthFinished(..)
        | Message::ProtonContactsToggled(..)
        | Message::ProtonContactsToggle(..)
        | Message::TogglePasswordVisible
        | Message::AccountPasswordChanged(..)
        | Message::AccountPresetChanged(..)
        | Message::AccountImapSecurityChanged(..)
        | Message::AccountSmtpSecurityChanged(..)
        | Message::AccountTest
        | Message::AccountTested(..)
        | Message::AccountSave
        | Message::AccountSaved(..)
        | Message::AccountRemove(..)
        | Message::AccountRemoveConfirmed(..)
        | Message::AccountRemoveCancelled
        | Message::AccountRemoved(..)
        | Message::AccountLabelDraft(..)
        | Message::AccountLabelCommit(..)
        | Message::AccountLabelRenamed(..)
        | Message::SetAccountColor(..)
        | Message::AccountColorSet(..) => Domain::Accounts,
        Message::OpenConversation(..)
        | Message::ToggleEarlier
        | Message::ConversationBack
        | Message::ArchiveConversation
        | Message::TrashConversation
        | Message::MarkUnread
        | Message::OpenMovePicker
        | Message::CloseMovePicker
        | Message::OpenReaderMenu
        | Message::CloseReaderMenu
        | Message::ReportSpam
        | Message::BlockSender
        | Message::PrintConversation
        | Message::MoveConversation(..)
        | Message::OpenDeleteConfirm
        | Message::CancelDeleteConfirm
        | Message::ConfirmDelete
        | Message::OpenUrl(..)
        | Message::Reply
        | Message::ReplyAll
        | Message::Forward
        | Message::HtmlRendered(..)
        | Message::HtmlTap(..)
        | Message::HtmlToggleSimplified(..)
        | Message::HtmlLoadRemote(..)
        | Message::MarkOpenedRead(..)
        | Message::LoadBody(..) => Domain::Reader,
        Message::OpenAttachment(..)
        | Message::SaveAttachmentAs { .. }
        | Message::SaveAttachmentChosen { .. }
        | Message::AttachmentSaved(..)
        | Message::PreviewAttachment { .. }
        | Message::AttachmentPreviewReady(..)
        | Message::CloseAttachmentPreview
        | Message::SaveAllAttachments(..)
        | Message::SaveAllFolderChosen { .. }
        | Message::AttachmentsSaved(..)
        | Message::AttachmentDestinationPicked { .. }
        | Message::AttachmentSavedToUri(..)
        | Message::AttachmentsSavedToTree(..) => Domain::Attachments,
        Message::Compose
        | Message::ComposeLoaded(..)
        | Message::OpenDraft(..)
        | Message::ComposeField(..)
        | Message::ComposeCaret(..)
        | Message::RecipientQueryReady(..)
        | Message::RecipientSuggestionsLoaded { .. }
        | Message::RecipientSuggestionChosen { .. }
        | Message::RecipientSuggestionMoved { .. }
        | Message::RecipientSuggestionDismissed(..)
        | Message::ComposeBody(..)
        | Message::ComposeSend
        | Message::ComposeAttach
        | Message::ComposeFilesPicked(..)
        | Message::ComposeAttachmentsRead(..)
        | Message::ComposeRemoveAttachment(..)
        | Message::ComposeSent(..)
        | Message::ComposeSaveDraft
        | Message::ComposeSaved(..)
        | Message::ComposeDiscard
        | Message::ComposeDiscarded(..)
        | Message::ComposeClose
        | Message::ComposeCollapseToggled
        | Message::ComposeShowCcBcc
        | Message::ComposeDividerGrabbed
        | Message::ComposeDividerDragged { .. }
        | Message::ComposeDividerReleased
        | Message::ComposeBack
        | Message::ComposeDeliveryChecked { .. } => Domain::Compose,
        Message::Settings
        | Message::CloseSettings
        | Message::OpenAdvanced
        | Message::CloseAdvanced
        | Message::Advanced(..)
        | Message::BackupDone(..)
        | Message::BackupsListed(..)
        | Message::RestoreAccessChecked(..)
        | Message::RestoreAccessRequested(..)
        | Message::RestoreChosen(..)
        | Message::RestoreConfirmed
        | Message::RestoreCancelled
        | Message::RestoreDone(..)
        | Message::ResetConfirmed
        | Message::ResetCancelled
        | Message::ResetDone(..)
        | Message::SettingsLoaded(..)
        | Message::SettingsSyncChanged(..)
        | Message::SettingsNotificationsToggled(..)
        | Message::SettingsBackgroundSyncToggled(..)
        | Message::SettingsPrefetchToggled(..)
        | Message::SettingsThemeChanged(..)
        | Message::SettingsListStyleChanged(..)
        | Message::SettingsCollapseBarToggled(..)
        | Message::SettingsHtmlEngineChanged(..)
        | Message::SettingsSave
        | Message::SettingsSaved(..)
        | Message::LearningPause(..)
        | Message::LearningClear(..)
        | Message::LearningRebuild(..)
        | Message::LearningClearConfirmed
        | Message::LearningRebuildConfirmed
        | Message::LearningActionCancelled
        | Message::LearningActionDone(..) => Domain::Settings,
    }
}

#[cfg(test)]
mod tests;

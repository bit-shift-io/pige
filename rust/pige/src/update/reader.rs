//! The open conversation: actions, menus, links and rendered HTML.

use super::*;

impl App {
    pub(super) fn update_reader(&mut self, message: Message) -> Task<Message> {
        match message {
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
            Message::ArchiveConversation => {
                self.dismiss(OverlayKind::ReaderMenu);
                if let Some(thread) = self.open_thread() {
                    return snapshot_task(async move { api::archive_thread(&thread).await });
                }
            }
            Message::TrashConversation => {
                self.dismiss(OverlayKind::ReaderMenu);
                if let Some(thread) = self.open_thread() {
                    return snapshot_task(async move { api::trash_thread(&thread).await });
                }
            }
            Message::MarkUnread => {
                self.dismiss(OverlayKind::ReaderMenu);
                if let Some(thread) = self.open_thread() {
                    return snapshot_task(async move { api::set_read(&thread, false).await });
                }
            }
            Message::OpenMovePicker => {
                self.dismiss(OverlayKind::ReaderMenu);
                self.open_overlay(Overlay::MovePicker);
            }
            Message::CloseMovePicker => self.dismiss(OverlayKind::MovePicker),
            Message::MoveConversation(folder) => {
                self.dismiss(OverlayKind::MovePicker);
                self.dismiss(OverlayKind::ReaderMenu);
                if let Some(thread) = self.open_thread() {
                    return snapshot_task(async move { api::move_thread(&thread, &folder).await });
                }
            }
            Message::OpenReaderMenu => self.open_overlay(Overlay::ReaderMenu),
            Message::CloseReaderMenu => self.dismiss(OverlayKind::ReaderMenu),
            Message::ReportSpam => {
                self.dismiss(OverlayKind::ReaderMenu);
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
                self.dismiss(OverlayKind::ReaderMenu);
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
                self.dismiss(OverlayKind::ReaderMenu);
                return self.show_toast("Printing isn't supported yet.".to_string());
            }
            Message::OpenDeleteConfirm => self.open_overlay(Overlay::DeleteConfirm),
            Message::CancelDeleteConfirm => self.dismiss(OverlayKind::DeleteConfirm),
            Message::ConfirmDelete => {
                self.dismiss(OverlayKind::DeleteConfirm);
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
                        Ok(ComposeSeed {
                            message,
                            ..Default::default()
                        }),
                    ));
                }
                if let Err(error) = api::open_url(&url) {
                    return self.show_toast(error);
                }
            }
            Message::Reply => return self.reply_or_forward(ReplyKind::Reply),
            Message::ReplyAll => return self.reply_or_forward(ReplyKind::ReplyAll),
            Message::Forward => return self.reply_or_forward(ReplyKind::Forward),
            Message::HtmlRendered(key, result) => return self.apply_html_render(key, result),
            Message::HtmlTap(page, x, y) => return self.html_tap(page, x, y),
            Message::HtmlToggleSimplified(message) => self.toggle_simplified(message),
            Message::HtmlLoadRemote(message) => {
                self.html.remote.insert(message);
            }
            #[allow(unreachable_patterns)]
            other => unreachable!("reader: unrouted message {other:?}"),
        }

        Task::none()
    }
}

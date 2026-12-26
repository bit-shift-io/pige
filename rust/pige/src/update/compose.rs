//! The composer: fields, recipients, dock divider, send and drafts.

use super::*;

impl App {
    pub(super) fn update_compose(&mut self, message: Message) -> Task<Message> {
        match message {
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
                        self.dock.collapsed = false;
                        self.dock.dragging = false;
                        self.dock.drag_y = None;
                        if let Some(compose) = self.compose.as_mut() {
                            return delivery_preview_task(compose);
                        }
                    }
                    None => {
                        return self.show_toast("Add an account before composing.".to_string());
                    }
                }
            }
            Message::ComposeLoaded(origin, result) => match result {
                Ok(seed) => {
                    self.drawer_open = false;
                    self.accounts_open = false;
                    let mut compose = ComposeState::from_message(seed.message, seed.id)
                        .with_attachments(seed.attachments);
                    compose.notice = seed.notice;
                    self.compose = Some(compose);
                    self.compose_origin = Some(origin);
                    self.dock.collapsed = false;
                    if let Some(compose) = self.compose.as_mut() {
                        return delivery_preview_task(compose);
                    }
                }
                Err(error) => return self.show_toast(error),
            },
            Message::OpenDraft(id) => {
                return Task::perform(
                    async move {
                        let entry = api::draft(&id)?;
                        let attachments = match &entry {
                            Some(entry) => api::draft_attachments(&entry.id)?,
                            None => Vec::new(),
                        };
                        Ok::<_, String>((entry, attachments))
                    },
                    |result| {
                        Message::ComposeLoaded(
                            ComposeOrigin::List,
                            match result {
                                Ok((Some(entry), attachments)) => Ok(ComposeSeed {
                                    id: Some(entry.id),
                                    message: entry.message,
                                    attachments,
                                    notice: None,
                                }),
                                Ok((None, _)) => Err("Draft was not found.".to_string()),
                                Err(error) => Err(error),
                            },
                        )
                    },
                );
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
                self.dock.collapsed = !self.dock.collapsed;
            }
            Message::ComposeDividerGrabbed => {
                // Active, but anchored by the first move: the divider strip
                // teleports under the cursor as the split changes, so deltas
                // are only meaningful between consecutive move events.
                self.dock.dragging = true;
                self.dock.drag_y = None;
            }
            Message::ComposeDividerDragged { y } => {
                if !self.dock.dragging {
                    return Task::none();
                }
                let Some(last_y) = self.dock.drag_y else {
                    // First move of the drag: seed the anchor, move nothing.
                    self.dock.drag_y = Some(y);
                    return Task::none();
                };
                self.dock.drag_y = Some(y);
                let pane = self.reader_pane_height();
                if pane <= 0.0 {
                    return Task::none();
                }
                let delta = y - last_y;
                let min_share = COMPOSER_MIN_HEIGHT / pane;
                let max_share = ((pane - READER_MIN_HEIGHT) / pane).max(min_share);
                self.dock.split = (self.dock.split - delta / pane).clamp(min_share, max_share);
            }
            Message::ComposeDividerReleased => {
                self.dock.dragging = false;
                self.dock.drag_y = None;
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
                // The text promises a file that is not attached: say so once.
                // Pressing Send again sends as written.
                if compose.forgot_attachment() && !compose.attachment_check_shown {
                    compose.attachment_check_shown = true;
                    compose.notice = Some(
                        "You mentioned an attachment, but no file is attached. Attach one, or press Send again to send without."
                            .to_string(),
                    );
                    return Task::none();
                }
                compose.busy = true;
                compose.notice = None;
                let attachments = compose.attachments.clone();
                return match compose.id.clone() {
                    // An existing draft sends in place: the same row becomes
                    // the submission, so the draft disappears from Drafts (and
                    // its provider copy is cleaned up after delivery) instead
                    // of lingering as a never-sent draft.
                    Some(id) => Task::perform(
                        async move { api::send_draft(&id, message, attachments).await },
                        Message::ComposeSent,
                    ),
                    None => {
                        Task::perform(api::send_mail(message, attachments), Message::ComposeSent)
                    }
                };
            }
            Message::ComposeAttach => {
                if self.compose.is_some() {
                    return attach_files_dialog();
                }
            }
            Message::ComposeFilesPicked(paths) => {
                // Drops can arrive with no composer open; only an open composer
                // takes files.
                if self.compose.is_none() || paths.is_empty() {
                    return Task::none();
                }
                return Task::perform(
                    async move {
                        let mut files = Vec::with_capacity(paths.len());
                        for path in paths {
                            files.push(api::attachment_from_file(&path).await);
                        }
                        files
                    },
                    Message::ComposeAttachmentsRead,
                );
            }
            Message::ComposeAttachmentsRead(files) => {
                if let Some(compose) = self.compose.as_mut() {
                    compose.add_attachments(files);
                }
            }
            Message::ComposeRemoveAttachment(id) => {
                if let Some(compose) = self.compose.as_mut() {
                    compose.remove_attachment(&id);
                }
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
                let attachments = compose.attachments.clone();
                compose.busy = true;
                compose.notice = None;
                return match id {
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
            #[allow(unreachable_patterns)]
            other => unreachable!("compose: unrouted message {other:?}"),
        }

        Task::none()
    }
}

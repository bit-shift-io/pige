//! Opening conversations, loading message bodies, and starting replies and forwards.

use super::*;

/// Open a conversation for the reader: load its messages, resolve the newest
/// message's body (from cache or through the account's provider session), and
/// install the resulting [`ConversationDetail`] as the selected conversation.
///
/// A provider that cannot read the text reports why (for example a single-part
/// message whose body itself is oversize); a missing or unreachable body degrades to
/// `body: None` so the reader always renders its chrome even offline.
pub async fn open_conversation(thread_id: &ThreadId) -> Result<ModelSnapshot, String> {
    // Phase 1: read the conversation, its cached body, and the fetch decision.
    let (messages, config, account, remote, cached, ctx, events, initial, generation) = {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        let messages = state
            .store
            .messages_for_thread(thread_id)
            .map_err(|error| format!("read conversation: {error}"))?;
        if messages.is_empty() {
            return Err(format!("unknown conversation {thread_id}"));
        }
        let account = state
            .store
            .accounts()
            .map_err(|error| format!("read accounts: {error}"))?
            .into_iter()
            .find(|account| account.id == messages[0].account_id)
            .ok_or_else(|| "conversation account missing".to_string())?;
        // The remote mapping names the body fetch. A native account with no
        // mapping opens its cached body (or an empty reader) without a fetch.
        let remote = state
            .store
            .remote_message(&account.id, &messages[0].id)
            .ok();
        let cached = state
            .store
            .body(&messages[0].id)
            .map_err(|error| format!("read cached body: {error}"))?;
        // The total RFC822 size includes attachments, so it never decides
        // whether the text can be shown; providers enforce their own caps on
        // the text itself and report an oversize body as a failure.
        state.invalidate_open();
        let generation = state.open_generation;
        let body = if let Some(cached) = &cached {
            document_from_body(cached)
                .map(|document| MessageBody::Document(std::sync::Arc::new(document)))
        } else {
            Some(MessageBody::Loading)
        };
        state.selected_conversation = Some(conversation_detail_from_store(
            &state.store,
            thread_id,
            &account.id,
            &messages,
            body,
        ));
        let initial = state.build_snapshot();
        let ctx = state
            .sessions
            .context(&account.id, INTERACTIVE_TIMEOUT)
            .ok();
        (
            messages,
            state.config.clone(),
            account,
            remote,
            cached,
            ctx,
            state.events.clone(),
            initial,
            generation,
        )
    };
    let _ = events.send(CoreEvent::SnapshotChanged);
    if cached.is_some() {
        return Ok(initial);
    }

    // Phase 2: fetch an uncached, under-cap body through the provider session.
    // A body read applies nothing durable, so it does not take the account's
    // sync/mutation gate: it opens its own connection and never blocks an
    // interactive read behind a background sync (or vice versa).
    let mut fetch_error = None;
    let fetched = match (remote, ctx) {
        (Some(remote), Some(ctx)) => {
            let providers = config.providers.clone();
            let account = account.clone();
            match body::fetch_body(&providers, &account, &ctx, &remote).await {
                Ok(content) => Some(content),
                Err(error) => {
                    log::warn!("open conversation {thread_id}: {error}");
                    fetch_error = Some(error);
                    None
                }
            }
        }
        _ => None,
    };

    // Phase 3: cache and build the detail under the lock, using the shared
    // store handle rather than opening a second connection.
    let snapshot = {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        let body = if let Some(cached) = cached {
            document_from_body(&cached)
                .map(|document| MessageBody::Document(std::sync::Arc::new(document)))
        } else if let Some(content) = &fetched {
            body::cache_body_content(&state.store, &messages[0].id, content)
                .map(|document| MessageBody::Document(std::sync::Arc::new(document)))
        } else {
            // A failed fetch (unsupported encryption, integrity failure,
            // oversize) surfaces its redacted reason instead of an empty body.
            fetch_error.map(MessageBody::Failed)
        };
        if generation != state.open_generation {
            return Ok(state.build_snapshot());
        }
        state.selected_conversation = Some(conversation_detail_from_store(
            &state.store,
            thread_id,
            &account.id,
            &messages,
            body,
        ));
        state.build_snapshot()
    };
    let _ = events.send(CoreEvent::SnapshotChanged);
    Ok(snapshot)
}

pub(super) fn conversation_detail_from_store(
    store: &Store,
    thread_id: &ThreadId,
    account_id: &AccountId,
    messages: &[StoredMessage],
    body: Option<MessageBody>,
) -> ConversationDetail {
    let attachments = match store.attachments(&messages[0].id) {
        Ok(attachments) => attachments,
        Err(error) => {
            log::warn!("read attachments {}: {error}", messages[0].id);
            Vec::new()
        }
    };
    // Earlier messages carry their cached bodies so "Earlier messages" can
    // show real content instead of names only. Reading cached SQLite rows is
    // cheap; a missing body degrades to `None` and the reader shows the
    // snippet and a "Load message" action.
    let earlier_bodies: HashMap<MessageId, MessageBody> = messages
        .iter()
        .skip(1)
        .filter_map(|message| {
            store.body(&message.id).ok().flatten().and_then(|cached| {
                document_from_body(&cached).map(|document| {
                    (
                        message.id.clone(),
                        MessageBody::Document(std::sync::Arc::new(document)),
                    )
                })
            })
        })
        .collect();
    build_conversation_detail(
        store,
        thread_id,
        account_id,
        messages,
        body,
        &earlier_bodies,
        attachments,
    )
}

/// Download one earlier message's body on demand (the reader's "Load"
/// action) and show it in the open conversation.
pub async fn load_message_body(message_id: &MessageId) -> Result<ModelSnapshot, String> {
    let (config, account, remote, ctx, events) = {
        let mut guard = lock_state();
        let state = guard.as_mut().ok_or_else(not_initialized_message)?;
        let message = state
            .store
            .message(message_id)
            .map_err(|error| format!("read message: {error}"))?
            .ok_or_else(|| format!("unknown message {message_id}"))?;
        let account = find_account(&state.store, &message.account_id)?;
        let remote = state
            .store
            .remote_message(&account.id, message_id)
            .map_err(|_| "this message has no provider identity".to_string())?;
        let ctx = state
            .sessions
            .context(&account.id, INTERACTIVE_TIMEOUT)
            .map_err(|_| not_initialized_message())?;
        set_open_body(state, message_id, MessageBody::Loading);
        (
            state.config.clone(),
            account,
            remote,
            ctx,
            state.events.clone(),
        )
    };
    let _ = events.send(CoreEvent::SnapshotChanged);

    let fetched = body::fetch_body(&config.providers, &account, &ctx, &remote).await;
    let snapshot = {
        let mut guard = lock_state();
        let state = guard.as_mut().ok_or_else(not_initialized_message)?;
        let body = match &fetched {
            Ok(content) => body::cache_body_content(&state.store, message_id, content)
                .map(|document| MessageBody::Document(std::sync::Arc::new(document)))
                .unwrap_or_else(|| MessageBody::Failed("the message has no readable body".into())),
            Err(error) => MessageBody::Failed(error.to_string()),
        };
        set_open_body(state, message_id, body);
        if let Some(detail) = state.selected_conversation.as_mut()
            && let Some(summary) = detail.messages.iter_mut().find(|m| &m.id == message_id)
        {
            summary.attachments = state.store.attachments(message_id).unwrap_or_default();
            summary.has_attachments |= !summary.attachments.is_empty();
        }
        state.build_snapshot()
    };
    let _ = events.send(CoreEvent::SnapshotChanged);
    match fetched {
        Ok(_) => Ok(snapshot),
        Err(error) => Err(error.to_string()),
    }
}

/// Replace one message's body in the open conversation, if it is open.
pub(super) fn set_open_body(state: &mut AppState, message_id: &MessageId, body: MessageBody) {
    if let Some(detail) = state.selected_conversation.as_mut()
        && let Some(summary) = detail.messages.iter_mut().find(|m| &m.id == message_id)
    {
        summary.body = Some(body);
    }
}

/// Build a reply draft for the newest message in a conversation. Recipients,
/// subject, In-Reply-To/References, and the quoted body are prefilled; the UI
/// only has to append the user's new text.
pub fn compose_reply(thread_id: &ThreadId) -> Result<OutgoingMessage, String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    let messages = state
        .store
        .messages_for_thread(thread_id)
        .map_err(|error| format!("read conversation: {error}"))?;
    let newest = messages
        .first()
        .ok_or_else(|| format!("unknown conversation {thread_id}"))?;
    let account = find_account(&state.store, &newest.account_id)?;
    let body = message_text(&state.store, newest);
    Ok(reply_message(&account, &newest.header, &body))
}

/// Build a reply-all draft for the newest message in a conversation: the
/// sender plus every other To/Cc recipient, minus the account itself.
pub fn compose_reply_all(thread_id: &ThreadId) -> Result<OutgoingMessage, String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    let messages = state
        .store
        .messages_for_thread(thread_id)
        .map_err(|error| format!("read conversation: {error}"))?;
    let newest = messages
        .first()
        .ok_or_else(|| format!("unknown conversation {thread_id}"))?;
    let account = find_account(&state.store, &newest.account_id)?;
    let body = message_text(&state.store, newest);
    Ok(reply_all_message(&account, &newest.header, &body))
}

/// Build a forward draft for the newest message in a conversation. No recipient
/// is guessed; the subject and quoted body are prefilled.
pub fn compose_forward(thread_id: &ThreadId) -> Result<OutgoingMessage, String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    let messages = state
        .store
        .messages_for_thread(thread_id)
        .map_err(|error| format!("read conversation: {error}"))?;
    let newest = messages
        .first()
        .ok_or_else(|| format!("unknown conversation {thread_id}"))?;
    let account = find_account(&state.store, &newest.account_id)?;
    let body = message_text(&state.store, newest);
    Ok(forward_message(&account, &newest.header, &body))
}

pub(super) fn find_account(store: &Store, id: &AccountId) -> Result<Account, String> {
    store
        .accounts()
        .map_err(|error| format!("read accounts: {error}"))?
        .into_iter()
        .find(|account| &account.id == id)
        .ok_or_else(|| format!("unknown account {id}"))
}

pub(super) fn message_text(store: &Store, message: &crate::mail::StoredMessage) -> String {
    // Prefer the plain-text part; an HTML-only message quotes its visible
    // text rather than just the one-line list preview.
    let body = store.body(&message.id).ok().flatten();
    let plain = body
        .as_ref()
        .and_then(|body| body.plain_text.clone())
        .filter(|text| !text.trim().is_empty());
    plain
        .or_else(|| {
            body.and_then(|body| body.html)
                .map(|html| crate::html::parse_html(&html, false).visible_text())
                .filter(|text| !text.trim().is_empty())
        })
        .unwrap_or_else(|| message.snippet.clone())
}

/// Assemble the reader view for a conversation, attaching the newest message's
/// resolved body and any cached bodies for earlier messages.
pub(super) fn build_conversation_detail(
    store: &Store,
    thread_id: &ThreadId,
    account_id: &AccountId,
    messages: &[StoredMessage],
    body: Option<MessageBody>,
    earlier_bodies: &HashMap<MessageId, MessageBody>,
    attachments: Vec<AttachmentPart>,
) -> ConversationDetail {
    let subject = messages
        .first()
        .map(|message| message.header.subject.clone())
        .unwrap_or_default();
    let summaries = messages
        .iter()
        .enumerate()
        .map(|(index, message)| MessageSummary {
            id: message.id.clone(),
            sender: sender_display(&message.header.from),
            sender_email: message
                .header
                .from
                .first()
                .map(|address| address.email.clone())
                .unwrap_or_default(),
            to: sender_display(&message.header.to),
            date: message.header.date,
            snippet: message.snippet.clone(),
            flags: message.flags,
            has_attachments: message.has_attachments || (index == 0 && !attachments.is_empty()),
            // Earlier messages list their own cached attachment metadata
            // (present once their body was downloaded).
            attachments: if index == 0 {
                attachments.clone()
            } else {
                store.attachments(&message.id).unwrap_or_default()
            },
            body: if index == 0 {
                body.clone()
            } else {
                earlier_bodies.get(&message.id).cloned()
            },
            signature: store
                .signature_status(&message.id)
                .unwrap_or(crate::providers::SignatureStatus::NotApplicable),
        })
        .collect();

    ConversationDetail {
        thread_id: thread_id.clone(),
        account_id: account_id.clone(),
        subject,
        messages: summaries,
    }
}

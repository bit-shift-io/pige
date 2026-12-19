//! Provider-routed body and attachment reads.
//!
//! Normal (IMAP) bodies and provider-normalized (for example Proton) bodies
//! arrive here as the same [`BodyContent`], so both go through the *same*
//! sanitizer and size limits: the raw HTML/plain parts are cached and parsed by
//! [`crate::html`] exactly as before, and the provider's attachment descriptors
//! are persisted with their remote ids so a later fetch names the part the way
//! the provider does.

use std::sync::Arc;

use crate::account::Account;
use crate::html::{MailDocument, parse_html, plain_text_document};
use crate::mail::{MessageId, snippet_from_parts};
use crate::providers::{
    BodyContent, OperationContext, ProviderFactory, ProviderSession, RemoteAttachmentId,
    RemoteMessageId,
};
use crate::store::{Body, Store};

use super::mailbox::{open_session, provider_message};
use super::now_unix;

/// Fetch one normalized body through the account's provider mailbox service.
///
/// The returned [`BodyContent`] is protocol-neutral: the caller never sees an
/// IMAP UID or a Proton reference. A `raw` representation, when present, is the
/// provider's original bytes, but the cached body always comes from the decoded
/// `html`/`plain_text` halves so a native body and an IMAP body render through
/// one pipeline.
pub(crate) async fn fetch_body(
    providers: &Arc<dyn ProviderFactory>,
    account: &Account,
    ctx: &OperationContext,
    remote: &RemoteMessageId,
) -> Result<BodyContent, String> {
    let mut session = open_session(providers, account, ctx).await?;
    fetch_body_with(&mut session, ctx, remote).await
}

/// Fetch one normalized body through an already-open session. A batch (the
/// body prefetch) opens one session per account and reuses it here, so the
/// connection count is bounded by the batch rather than the message count.
pub(crate) async fn fetch_body_with(
    session: &mut ProviderSession,
    ctx: &OperationContext,
    remote: &RemoteMessageId,
) -> Result<BodyContent, String> {
    let service = session.mailbox_service().map_err(provider_message)?;
    // A stalled provider body read must not outlive the operation deadline.
    ctx.bound(service.body(remote, ctx))
        .await
        .map_err(provider_message)
}

/// Fetch one attachment's bytes through the account's provider mailbox service,
/// naming the message and part by their provider identities.
pub(crate) async fn fetch_attachment(
    providers: &Arc<dyn ProviderFactory>,
    account: &Account,
    ctx: &OperationContext,
    message: &RemoteMessageId,
    attachment: &RemoteAttachmentId,
) -> Result<Vec<u8>, String> {
    let mut session = open_session(providers, account, ctx).await?;
    let service = session.mailbox_service().map_err(provider_message)?;
    ctx.bound(service.attachment(message, attachment, ctx))
        .await
        .map_err(provider_message)
}

/// Persist a fetched provider body: the decoded text/HTML through the shared
/// cache path, the signature trust state, and the attachment descriptors (with
/// their remote ids). Returns the renderable document, or `None` when the body
/// carried no readable text.
pub(crate) fn cache_body_content(
    store: &Store,
    message_id: &MessageId,
    content: &BodyContent,
) -> Option<MailDocument> {
    // Signature status is part of the body, independent of whether the text
    // decoded; record it even for an Unsupported/Unsigned body.
    if let Err(error) = store.set_signature_status(message_id, content.signature) {
        log::warn!("cache signature status {message_id}: {error}");
    }
    // Attachment metadata (with remote ids) comes from the same fetch. Storing
    // it also recomputes the message's attachment flag and thread aggregate.
    if let Err(error) = store.store_provider_attachments(message_id, &content.attachments) {
        log::warn!("cache attachments {message_id}: {error}");
    }

    let body = Body {
        plain_text: content.plain_text.clone(),
        html: content.html.clone(),
        fetched_at: now_unix(),
    };
    let document = provider_document(content.plain_text.as_deref(), content.html.as_deref());
    if document.is_none()
        && let Err(error) = store.set_body_state(message_id, "none")
    {
        log::warn!("record unreadable body {message_id}: {error}");
    }
    if document.is_some()
        && let Err(error) = store.upsert_body(message_id, &body)
    {
        log::warn!("cache body {message_id}: {error}");
    }
    // A decoded body also repairs the list preview.
    if let Some(snippet) = snippet_from_parts(body.plain_text.as_deref(), body.html.as_deref())
        && let Err(error) = store.set_snippet(message_id, &snippet)
    {
        log::warn!("update preview {message_id}: {error}");
    }
    document
}

/// Build a [`MailDocument`] from a provider body's text halves, preferring HTML
/// exactly as the cached-body path does.
pub(crate) fn provider_document(
    plain_text: Option<&str>,
    html: Option<&str>,
) -> Option<MailDocument> {
    // HTML that sanitizes to nothing (oversize, or nothing but stripped
    // markup) must not hide a readable plain-text part.
    if let Some(html) = html {
        let document = parse_html(html, false);
        if !document.is_empty() || plain_text.is_none() {
            return Some(document);
        }
    }
    plain_text.map(plain_text_document)
}

/// Build a [`MailDocument`] from a cached body, preferring HTML.
pub(crate) fn document_from_body(body: &Body) -> Option<MailDocument> {
    provider_document(body.plain_text.as_deref(), body.html.as_deref())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::account::{Account, AccountId, MailBackend};
    use crate::providers::ProviderFactory;
    use crate::providers::fake::{FakeProviderFactory, FakeProviderSession};

    fn account() -> Account {
        Account {
            id: AccountId("acc-body-deadline".to_string()),
            label: "Proton".to_string(),
            email: "person@proton.example".to_string(),
            display_name: "Person".to_string(),
            backend: MailBackend::proton(None),
            contact_sources: Vec::new(),
            sort_order: 0,
            color: None,
        }
    }

    /// A stalled body read must not outlive the operation deadline.
    #[tokio::test]
    async fn hanging_body_fetch_is_bounded() {
        let factory = FakeProviderFactory::new()
            .session(FakeProviderSession::new().delay(Duration::from_secs(5)));
        let account = account();
        let open_ctx =
            OperationContext::with_timeout(account.id.clone(), 1, Duration::from_secs(30));
        let mut session = factory.open(&account, &open_ctx).await.expect("open");
        let ctx = OperationContext::with_timeout(account.id.clone(), 1, Duration::from_millis(50));

        let started = Instant::now();
        let result = fetch_body_with(&mut session, &ctx, &RemoteMessageId::new("m1")).await;
        assert!(result.is_err(), "a stalled body read must fail");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a stalled body read must be bounded by the operation deadline"
        );
    }
}

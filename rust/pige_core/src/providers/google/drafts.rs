//! Native Gmail draft persistence behind the provider boundary.
//!
//! Gmail stores a draft as a named draft resource wrapping the exact RFC 5322
//! bytes. The adapter's protocol details:
//!
//! - The **draft resource id is the remote identity**. Gmail assigns it on
//!   `drafts.create` and keeps it on `drafts.update`. The stored bytes carry
//!   the draft's stable RFC Message-ID, which is what later two-way sync dedups
//!   on, so every push replaces the same Message-ID.
//! - The bytes are passed through unchanged, `Bcc` header included: Gmail
//!   derives the draft's recipients from the RFC headers and strips Bcc from
//!   copies it later delivers.
//! - **Delete is idempotent**: a 404 means the draft is already gone (sent or
//!   removed elsewhere), and that is a success.

use async_trait::async_trait;
use base64::Engine as _;

use crate::providers::error::ProviderError;
use crate::providers::traits::DraftService;
use crate::providers::types::{DraftIdentity, DraftPayload, OperationContext, ProviderDraft};
use crate::send::compose::raw_message_id;

use super::client::{DraftResponse, GmailApi, Header, Message};
use super::normalize::DRAFTS_LABEL;

/// Client-managed draft copies as Gmail draft resources.
pub struct GmailDrafts {
    api: GmailApi,
}

impl GmailDrafts {
    pub fn new(client: super::GoogleClient, user: impl Into<String>) -> Self {
        Self {
            api: GmailApi::new(client, user),
        }
    }
}

/// Delete one Gmail draft resource, treating an already-absent draft as
/// success. Both draft sync and send finalization remove the same resource, so
/// the 404-tolerant rule lives in one place.
pub(crate) async fn delete_gmail_draft(
    api: &GmailApi,
    identity: &DraftIdentity,
    ctx: &OperationContext,
) -> Result<(), ProviderError> {
    ctx.ensure_active()?;
    match api.delete_draft(&identity.remote_id, ctx).await {
        Ok(()) => Ok(()),
        // The draft is already gone — sent, or removed elsewhere. That is
        // the state the caller wanted.
        Err(error) if error.kind == crate::providers::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[async_trait]
impl DraftService for GmailDrafts {
    async fn create_draft(
        &mut self,
        draft: &DraftPayload,
        ctx: &OperationContext,
    ) -> Result<DraftIdentity, ProviderError> {
        ctx.ensure_active()?;
        draft_message_id(&draft.raw)?;
        let response = self.api.create_draft(&draft.raw, ctx).await?;
        draft_identity(response)
    }

    async fn update_draft(
        &mut self,
        identity: &DraftIdentity,
        draft: &DraftPayload,
        ctx: &OperationContext,
    ) -> Result<DraftIdentity, ProviderError> {
        ctx.ensure_active()?;
        draft_message_id(&draft.raw)?;
        match self
            .api
            .update_draft(&identity.remote_id, &draft.raw, ctx)
            .await
        {
            Ok(response) => draft_identity(response),
            // The server copy was deleted while the row was dirty (webmail
            // cleanup, another device). Recreate it under the same Message-ID
            // instead of wedging the row: a 404 on every pass would stick,
            // and the pull skips dirty rows, so nothing would ever heal it.
            Err(error) if error.kind == crate::providers::ErrorKind::NotFound => {
                self.create_draft(draft, ctx).await
            }
            Err(error) => Err(error),
        }
    }

    async fn delete_draft(
        &mut self,
        identity: &DraftIdentity,
        ctx: &OperationContext,
    ) -> Result<(), ProviderError> {
        delete_gmail_draft(&self.api, identity, ctx).await
    }

    async fn list_drafts(
        &mut self,
        ctx: &OperationContext,
    ) -> Result<Vec<ProviderDraft>, ProviderError> {
        let mut listed = Vec::new();
        let mut page_token = None;
        loop {
            ctx.ensure_active()?;
            let page = self.api.list_drafts(page_token.as_deref(), ctx).await?;
            for reference in &page.drafts {
                let id = reference.id.trim();
                if id.is_empty() {
                    continue;
                }
                // The list response names the resource only. The Message-ID
                // (the merge's dedup key) and `internalDate` (the
                // last-write-wins timestamp) live on the stored message, and
                // the metadata format carries both without the bytes: a quiet
                // account costs one listing and no body downloads.
                match self.api.get_draft_metadata(id, ctx).await {
                    Ok(stored) => {
                        if let Some(draft) = listed_draft(stored) {
                            listed.push(draft);
                        }
                    }
                    // Deleted between the list page and this fetch: it no
                    // longer exists, so it is not listed.
                    Err(error) if error.kind == crate::providers::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                }
            }
            page_token = page.next_page_token.filter(|token| !token.is_empty());
            if page_token.is_none() {
                return Ok(listed);
            }
        }
    }

    async fn fetch_draft(
        &mut self,
        identity: &DraftIdentity,
        ctx: &OperationContext,
    ) -> Result<Option<Vec<u8>>, ProviderError> {
        ctx.ensure_active()?;
        match self.api.get_draft(&identity.remote_id, ctx).await {
            Ok(response) => {
                let encoded = response
                    .message
                    .and_then(|message| message.raw)
                    .ok_or_else(|| {
                        ProviderError::transient("Gmail did not return the stored draft bytes")
                    })?;
                let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(encoded.trim())
                    .map_err(|error| {
                        ProviderError::transient("the stored draft bytes could not be decoded")
                            .with_source_detail(error.to_string())
                    })?;
                Ok(Some(raw))
            }
            // Deleted between the listing and this fetch: nothing to pull.
            Err(error) if error.kind == crate::providers::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// One listed draft resource as the merge sees it: the resource id for
/// updates, the stored message's Message-ID for dedup, and `internalDate` for
/// last-write-wins.
fn listed_draft(response: DraftResponse) -> Option<ProviderDraft> {
    let remote_id = response.id.trim().to_string();
    if remote_id.is_empty() {
        return None;
    }
    let message = response.message.unwrap_or_default();
    let message_id = message
        .payload
        .as_ref()
        .and_then(|payload| header_value(&payload.headers, "Message-ID"))
        .filter(|value| !value.trim().is_empty());
    Some(ProviderDraft {
        identity: DraftIdentity {
            remote_id,
            folder: DRAFTS_LABEL.to_string(),
            provider_updated_at: message_time(&message),
        },
        message_id,
    })
}

fn header_value(headers: &[Header], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case(name))
        .map(|header| header.value.trim().to_string())
}

/// The identity of a stored draft resource. The provider timestamp is Gmail's
/// `internalDate`, reported as an epoch-millisecond string and stored as Unix
/// seconds like every other provider identity.
fn draft_identity(response: DraftResponse) -> Result<DraftIdentity, ProviderError> {
    let remote_id = response.id.trim().to_string();
    if remote_id.is_empty() {
        return Err(ProviderError::transient(
            "Gmail did not name the stored draft",
        ));
    }
    Ok(DraftIdentity {
        remote_id,
        folder: DRAFTS_LABEL.to_string(),
        provider_updated_at: response.message.as_ref().and_then(message_time),
    })
}

fn message_time(message: &Message) -> Option<i64> {
    let millis: i64 = message.internal_date.as_deref()?.parse().ok()?;
    (millis > 0).then_some(millis / 1000)
}

/// The draft bytes must carry the Message-ID that later sync dedups by.
fn draft_message_id(raw: &[u8]) -> Result<String, ProviderError> {
    raw_message_id(raw).ok_or_else(|| {
        ProviderError::new(
            crate::providers::ErrorKind::Forbidden,
            "the draft has no Message-ID to identify it",
        )
    })
}

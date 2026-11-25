//! Native Proton draft persistence behind the provider boundary.
//!
//! A Proton draft is a server-side message entity whose body is always
//! encrypted to the sender's own address key — the same encryption path a
//! submission's prepared draft uses. Drafts and submissions share those server
//! entities, which shapes the adapter's protocol details:
//!
//! - The **entity id is the remote identity**. The stored entity records the
//!   draft's stable RFC Message-ID as its `ExternalID`, which is what later
//!   two-way sync dedups on, so every push replaces the same Message-ID.
//! - The body is encrypted to self on every create and update; the plaintext
//!   never crosses the wire and never reaches the server.
//! - **Delete is idempotent**: a draft that was already sent (its entity moved
//!   to Sent) or already removed no longer exists as a draft, and deleting it
//!   is a success.

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::account::Account;
use crate::mail::Address;
use crate::providers::ErrorKind;
use crate::providers::error::ProviderError;
use crate::providers::traits::DraftService;
use crate::providers::types::{DraftIdentity, DraftPayload, OperationContext, ProviderDraft};
use crate::send::OutgoingMessage;
use crate::send::compose::{build_mime_for_draft, raw_message_id};

use proton_core::api;
use proton_core::crypto::keys::AddressKeys;
use proton_core::model::enums::label_ids;
use proton_core::model::message::Message;

use super::client::{ProtonClient, map_proton_error};
use super::mailbox::decrypt_body;
use super::normalize::addresses;
use super::submission::{looks_like_remote_id, recipient_list};

/// How many draft entities one listing page may carry. Pages are followed
/// until the listing is exhausted; drafts are few, so this bounds the pass.
const LIST_PAGE_SIZE: u32 = 150;
/// A hard ceiling on listing pages so a misbehaving server cannot spin the
/// sync pass forever. Generous on purpose: a ceiling hit with entities
/// remaining aborts the pull rather than presenting a truncated listing.
const MAX_LIST_PAGES: u32 = 100;

/// Client-managed draft copies as encrypted Proton draft entities.
pub struct ProtonDrafts {
    client: ProtonClient,
    sender: String,
    account_id: crate::account::AccountId,
}

impl ProtonDrafts {
    pub fn new(client: ProtonClient, account: &Account) -> Self {
        Self {
            client,
            sender: account.email.trim().to_string(),
            account_id: account.id.clone(),
        }
    }
    /// The unlocked address key ring the draft body encrypts to.
    fn sender_keys(&self) -> Result<AddressKeys, ProviderError> {
        if self.sender.is_empty() {
            return Err(ProviderError::forbidden(
                "the Proton sender address is empty",
            ));
        }
        self.client.unlocked_keys().with_keys(|keys| {
            keys.address_for_email(&self.sender)
                .filter(|address| !address.keys.is_empty())
                .cloned()
                .ok_or_else(|| {
                    ProviderError::forbidden(format!(
                        "the sender address {} is not an unlocked Proton address",
                        self.sender
                    ))
                })
        })?
    }

    /// The encrypted draft entity payload. Only the body is sealed; subject
    /// and recipient metadata stay plaintext, exactly like a submission's
    /// prepared draft.
    fn draft_entity(
        &self,
        draft: &DraftPayload,
        sender: &AddressKeys,
    ) -> Result<Value, ProviderError> {
        let external_id = draft_message_id(&draft.raw)?;
        let provider = proton_core::crypto::provider();
        let body = proton_core::crypto::encrypt_self_draft(&provider, sender, &draft.message.body)
            .map_err(map_proton_error)?;
        Ok(json!({
            "ToList": recipient_list(&draft.message.to),
            "CCList": recipient_list(&draft.message.cc),
            "BCCList": recipient_list(&draft.message.bcc),
            "Subject": draft.message.subject,
            "Sender": { "Address": sender.email, "Name": "" },
            "Body": body,
            "MIMEType": "text/plain",
            "ExternalID": external_id,
        }))
    }

    /// A stored draft's RFC 5322 bytes, rebuilt around the entity's own
    /// Message-ID.
    ///
    /// Proton drafts arrive encrypted and are decrypted through the same path
    /// the reader uses — never an adapter-local scheme. The entity carries
    /// plaintext metadata and an armored body rather than MIME, so the bytes
    /// are re-rendered from the decrypted content with the ExternalID pinned:
    /// a later edit pushes back over the same Message-ID.
    fn stored_bytes(&self, message: &Message) -> Result<Vec<u8>, ProviderError> {
        let (body, _verdict) = decrypt_body(&self.client, message, &[])?;
        let outgoing = OutgoingMessage {
            account_id: self.account_id.clone(),
            to: addresses(&message.meta.to_list),
            cc: addresses(&message.meta.cc_list),
            bcc: addresses(&message.meta.bcc_list),
            subject: message.meta.subject.clone(),
            body: String::from_utf8_lossy(&body).to_string(),
            in_reply_to: None,
            references: Vec::new(),
        };
        let sender = Address::new(None, self.sender.clone());
        // Threading headers are not recoverable here: the entity metadata
        // carries no In-Reply-To/References (see the same limitation in
        // `normalize::header`), so a pulled reply draft re-sent from pige
        // loses its RFC threading until a full-header fetch lands. Proton's
        // own conversation threading is unaffected — the create/update
        // requests carry ParentID.
        build_mime_for_draft(&sender, &outgoing, &[], message.meta.external_id.as_deref()).map_err(
            |error| {
                ProviderError::transient("the stored Proton draft could not be re-rendered")
                    .with_source_detail(error.to_string())
            },
        )
    }
}

/// Permanently delete a Proton draft entity, treating an already-absent entity
/// as success. Draft sync and send finalization remove the same artifact, so
/// the 404-tolerant rule lives in one place.
pub(crate) async fn delete_proton_draft(
    client: &ProtonClient,
    identity: &DraftIdentity,
    ctx: &OperationContext,
) -> Result<(), ProviderError> {
    ctx.ensure_active()?;
    let http = client.request_http(ctx).await?;
    let requested = api::messages::delete(&http, std::slice::from_ref(&identity.remote_id)).await;
    match http.finish(requested) {
        Ok(()) => Ok(()),
        // The draft is already gone — sent, or removed elsewhere. That is
        // the state the caller wanted.
        Err(error) if error.kind == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[async_trait]
impl DraftService for ProtonDrafts {
    async fn create_draft(
        &mut self,
        draft: &DraftPayload,
        ctx: &OperationContext,
    ) -> Result<DraftIdentity, ProviderError> {
        ctx.ensure_active()?;
        let sender = self.sender_keys()?;
        let entity = self.draft_entity(draft, &sender)?;
        let mut body = json!({ "Message": entity });
        if let Some(parent) = draft.message.in_reply_to.as_deref()
            && looks_like_remote_id(parent)
        {
            body["ParentID"] = json!(parent);
            body["Action"] = json!(0);
        }

        let http = self.client.request_http(ctx).await?;
        let created = draft_write(http.finish(api::messages::create_draft(&http, body).await))?;
        ctx.ensure_active()?;
        Ok(draft_identity(created))
    }

    async fn update_draft(
        &mut self,
        identity: &DraftIdentity,
        draft: &DraftPayload,
        ctx: &OperationContext,
    ) -> Result<DraftIdentity, ProviderError> {
        ctx.ensure_active()?;
        let sender = self.sender_keys()?;
        let entity = self.draft_entity(draft, &sender)?;
        let body = json!({ "Message": entity });

        let http = self.client.request_http(ctx).await?;
        let requested = api::messages::update_draft(&http, &identity.remote_id, body).await;
        match draft_write(http.finish(requested)) {
            Ok(updated) => {
                ctx.ensure_active()?;
                Ok(draft_identity(updated))
            }
            // The server copy was deleted while the row was dirty (webmail
            // cleanup, another device). Recreate it under the same ExternalID
            // instead of wedging the row: a 404 on every pass would stick,
            // and the pull skips dirty rows, so nothing would ever heal it.
            Err(error) if error.kind == ErrorKind::NotFound => self.create_draft(draft, ctx).await,
            Err(error) => Err(error),
        }
    }

    async fn delete_draft(
        &mut self,
        identity: &DraftIdentity,
        ctx: &OperationContext,
    ) -> Result<(), ProviderError> {
        delete_proton_draft(&self.client, identity, ctx).await
    }

    async fn list_drafts(
        &mut self,
        ctx: &OperationContext,
    ) -> Result<Vec<ProviderDraft>, ProviderError> {
        let mut listed = Vec::new();
        let mut page = 0u32;
        loop {
            ctx.ensure_active()?;
            let http = self.client.request_http(ctx).await?;
            let query = api::messages::ListQuery {
                label_id: Some(label_ids::DRAFTS.to_string()),
                page: Some(page),
                page_size: Some(LIST_PAGE_SIZE),
                ..Default::default()
            };
            let (total, messages) =
                http.finish(api::messages::list_messages(&http, &query).await)?;
            listed.extend(messages.into_iter().map(listed_draft));
            page += 1;
            // Stop when the listing is exhausted. Hitting the page ceiling
            // with entities remaining is an abort, never a partial listing:
            // the pull treats a complete listing as the authority for what
            // exists, so a truncated one would delete local rows whose server
            // copies live on later pages.
            if listed.len() as u32 >= total {
                return Ok(listed);
            }
            if page >= MAX_LIST_PAGES {
                return Err(ProviderError::transient(format!(
                    "the Proton draft listing is truncated: {} of {total} drafts \
                     fit within {MAX_LIST_PAGES} pages",
                    listed.len()
                )));
            }
        }
    }

    async fn fetch_draft(
        &mut self,
        identity: &DraftIdentity,
        ctx: &OperationContext,
    ) -> Result<Option<Vec<u8>>, ProviderError> {
        ctx.ensure_active()?;
        let http = self.client.request_http(ctx).await?;
        match http.finish(api::messages::get_message(&http, &identity.remote_id).await) {
            Ok(message) => Ok(Some(self.stored_bytes(&message)?)),
            // Deleted between the listing and this fetch: nothing to pull.
            Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// One listed draft entity as the merge sees it: the entity id for updates,
/// the ExternalID Message-ID for dedup, and the server `Time` for
/// last-write-wins.
fn listed_draft(meta: proton_core::model::message::MessageMetadata) -> ProviderDraft {
    ProviderDraft {
        identity: DraftIdentity {
            remote_id: meta.id,
            folder: label_ids::DRAFTS.to_string(),
            provider_updated_at: (meta.time > 0).then_some(meta.time),
        },
        message_id: meta
            .external_id
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty()),
    }
}

/// A write whose failure is either a definite provider refusal or an outcome
/// that can no longer be confirmed (never silently retried).
fn draft_write(result: Result<Message, ProviderError>) -> Result<Message, ProviderError> {
    match result {
        Ok(message) => Ok(message),
        Err(error)
            if matches!(
                error.kind,
                ErrorKind::Forbidden
                    | ErrorKind::NotFound
                    | ErrorKind::Conflict
                    | ErrorKind::Unsupported
                    | ErrorKind::CursorInvalid
            ) =>
        {
            Err(error)
        }
        Err(error) => Err(ProviderError::unknown_write_outcome(
            "the Proton draft outcome could not be confirmed",
        )
        .with_source_detail(error.safe_message)),
    }
}

/// The identity of a stored draft entity. The server-reported `Time` is the
/// provider's modification timestamp; store Unix seconds like every other
/// provider identity.
fn draft_identity(message: Message) -> DraftIdentity {
    DraftIdentity {
        remote_id: message.meta.id,
        folder: label_ids::DRAFTS.to_string(),
        provider_updated_at: (message.meta.time > 0).then_some(message.meta.time),
    }
}

/// The draft bytes must carry the Message-ID that later sync dedups by.
fn draft_message_id(raw: &[u8]) -> Result<String, ProviderError> {
    raw_message_id(raw).ok_or_else(|| {
        ProviderError::new(
            ErrorKind::Forbidden,
            "the draft has no Message-ID to identify it",
        )
    })
}

//! Outgoing mail: compose helpers, MIME generation, SMTP delivery, and the
//! persistent outbox.

pub mod compose;
pub mod draft_sync;
pub mod outbox;
pub mod submission;

use crate::account::AccountId;
use crate::mail::Address;
use crate::transport::{SendError, SmtpSender};

pub use compose::{
    ComposeError, build_mime, build_mime_for_draft, build_mime_with_parts,
    build_mime_with_parts_for_api, forward_message, forward_subject, mailto_message, quote_body,
    raw_message_id, reply_all_message, reply_message, reply_subject,
};
pub use draft_sync::{DraftPullReport, flush_draft_pushes, pull_drafts, push_draft};
pub use outbox::{
    DraftSync, DraftSyncState, OutboxEntry, OutboxId, OutboxReport, OutboxState, discard_draft,
    drafts, flush_outbox, flush_outbox_smtp_only, list_outbox, outbox_entry, queue_send,
    save_draft, save_draft_with_parts, update_draft, update_draft_with_parts,
};
pub use submission::{
    MAX_SUBMISSION_ATTACHMENT_BYTES, SubmissionObserver, SubmissionState, flush_provider_outbox,
    flush_provider_outbox_with_observer, queue_submission, validate_attachments,
};

/// A plain-text message ready to be sent. Attachments travel beside it as
/// structured parts (see `SubmissionAttachment`), not inside this struct.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OutgoingMessage {
    pub account_id: AccountId,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub subject: String,
    pub body: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
}

impl OutgoingMessage {
    /// Every envelope recipient, in To, Cc, Bcc order.
    pub fn recipients(&self) -> Vec<Address> {
        self.to
            .iter()
            .chain(self.cc.iter())
            .chain(self.bcc.iter())
            .cloned()
            .collect()
    }
}

/// Build the raw message and submit it. The returned bytes are exactly what the
/// SMTP transport accepted, so callers can persist them for the Sent APPEND.
pub async fn deliver(
    smtp: &mut dyn SmtpSender,
    from: &Address,
    message: &OutgoingMessage,
) -> Result<Vec<u8>, SendError> {
    let raw = build_mime(from, message).map_err(|error| SendError(error.to_string()))?;
    let recipients = message.recipients();
    if recipients.is_empty() {
        return Err(SendError("message has no recipients".to_string()));
    }
    smtp.send_raw(from, &recipients, &raw).await?;
    Ok(raw)
}

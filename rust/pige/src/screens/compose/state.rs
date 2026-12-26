//! Composer state: fields, recipients, delivery preview and attachments.

use iced::widget::text_editor;
use pige_core::account::AccountId;
use pige_core::api::{DeliveryPreview, DeliveryPreviewError, RecipientSuggestion};
use pige_core::mail::Address;
use pige_core::providers::SubmissionAttachment;
use pige_core::send::{MAX_SUBMISSION_ATTACHMENT_BYTES, OutboxId, OutgoingMessage};

use super::*;
use crate::components::{self};

/// Which compose text field changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposeField {
    To,
    Cc,
    Bcc,
    Subject,
}

impl ComposeField {
    /// Whether this field holds recipient addresses and therefore offers
    /// autocomplete.
    pub fn is_recipient(self) -> bool {
        matches!(self, Self::To | Self::Cc | Self::Bcc)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::To => "To",
            Self::Cc => "Cc",
            Self::Bcc => "Bcc",
            Self::Subject => "Subject",
        }
    }
}

/// Identity of one autocomplete request.
///
/// The generation changes on every keystroke, caret move, acceptance, or
/// dismissal. A response is only allowed to touch the compose form when all of
/// these fields still describe the active field: a slow answer for another
/// account, field, token, or generation is dropped instead of replacing a
/// completed address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecipientRequestKey {
    pub generation: u64,
    pub account_id: AccountId,
    pub field: ComposeField,
    /// UTF-8 byte offset of the first byte of the active token.
    pub token_start: usize,
    /// UTF-8 byte offset one past the last byte of the active token.
    pub token_end: usize,
    pub query: String,
}

/// The suggestions currently offered for one request and the highlighted row.
#[derive(Debug, Clone)]
pub struct RecipientSuggestionList {
    pub key: RecipientRequestKey,
    pub items: Vec<RecipientSuggestion>,
    pub selected: usize,
}

/// A prefill for the compose screen: a new reply/forward (no id) or an existing
/// draft being edited (id set).
#[derive(Debug, Clone, Default)]
pub struct ComposeSeed {
    pub id: Option<OutboxId>,
    pub message: OutgoingMessage,
    /// Files that come with the prefill: a reopened draft's attachments, or the
    /// original's files on a forward.
    pub attachments: Vec<SubmissionAttachment>,
    /// Something the user should know about the prefill (a forward whose
    /// attachments could not be fetched), shown beside the fields.
    pub notice: Option<String>,
}

/// Mail servers commonly refuse messages near 25 MB, and base64 encoding makes
/// the sent message about a third larger than the files. Past this much the
/// composer warns before the provider rejects the send.
pub const ATTACHMENT_WARN_BYTES: u64 = 18 * 1024 * 1024;

/// Words that suggest the sender meant to attach something.
pub(crate) const ATTACHMENT_WORDS: [&str; 6] = [
    "attached",
    "attachment",
    "attachments",
    "attaching",
    "enclosed",
    "enclosing",
];

/// The recipient-level delivery classification shown beside the fields.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DeliveryState {
    #[default]
    Unknown,
    Checking,
    Ready(DeliveryPreview),
    /// The provider refused the policy (missing key, unverified key, lookup
    /// failure). The message is actionable and sending stays blocked.
    Blocked(String),
}

/// One renderable delivery line. `encrypted` is false for ordinary external
/// recipients so the UI can never paint an encryption badge for cleartext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryNotice {
    pub message: String,
    pub encrypted: bool,
    pub warning: bool,
}

/// Describe the current delivery classification for the compose form.
pub fn delivery_notice(state: &DeliveryState) -> Option<DeliveryNotice> {
    match state {
        DeliveryState::Unknown => None,
        DeliveryState::Checking => Some(DeliveryNotice {
            message: "Checking how each recipient will receive this message…".to_string(),
            encrypted: false,
            warning: false,
        }),
        DeliveryState::Blocked(error) => Some(DeliveryNotice {
            message: format!("Cannot send yet: {error}"),
            encrypted: false,
            warning: true,
        }),
        DeliveryState::Ready(preview) => {
            if preview.recipients.is_empty() {
                return None;
            }
            let ordinary: Vec<&str> = preview
                .ordinary_external()
                .into_iter()
                .map(|address| address.email.as_str())
                .collect();
            if !ordinary.is_empty() {
                let encrypted = preview
                    .recipients
                    .iter()
                    .filter(|recipient| recipient.class.is_encrypted())
                    .count();
                return Some(DeliveryNotice {
                    message: if encrypted > 0 {
                        format!(
                            "Encrypted for {} recipient(s); {} will receive ordinary external mail, not end-to-end encrypted: {}.",
                            encrypted,
                            ordinary.len(),
                            ordinary.join(", ")
                        )
                    } else {
                        format!(
                            "Ordinary external delivery: this message is not end-to-end encrypted for {}.",
                            ordinary.join(", ")
                        )
                    },
                    encrypted: false,
                    warning: true,
                });
            }
            Some(DeliveryNotice {
                message: format!(
                    "End-to-end encrypted delivery for {} recipient(s).",
                    preview.recipients.len()
                ),
                encrypted: true,
                warning: false,
            })
        }
    }
}

/// Everything the compose screen remembers between messages.
pub struct ComposeState {
    /// Set when editing a saved draft, so Save replaces instead of duplicating.
    pub id: Option<OutboxId>,
    pub account_id: AccountId,
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub body: text_editor::Content,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub busy: bool,
    /// Inline failure, kept beside the fields so the user can fix it without
    /// losing their text.
    pub notice: Option<String>,
    /// The recipient field that most recently held the caret. `None` while a
    /// non-recipient field (Subject/body) is active.
    pub recipient_field: Option<ComposeField>,
    /// The active recipient caret as a UTF-8 byte offset.
    pub recipient_caret: usize,
    /// Monotonic identity for autocomplete requests; never persisted.
    pub recipient_generation: u64,
    /// Results for the current request. Keyboard, touch and rendering all read
    /// this same list.
    pub recipient_suggestions: Option<RecipientSuggestionList>,
    /// Set only by an explicit `accept_suggestion`. The update loop records it
    /// through the core API; typing and merely showing results never do.
    pub pending_selection: Option<Address>,
    /// Latest recipient-delivery classification. It is advisory presentation
    /// only; the provider re-resolves policy before delivery.
    pub delivery: DeliveryState,
    /// Monotonic identity for debounced delivery previews.
    pub delivery_generation: u64,
    /// Cc and Bcc lines are hidden until asked for, or while either holds text.
    pub show_cc_bcc: bool,
    /// A reopened draft as it was loaded, so closing it unedited does not
    /// save it again (which would re-date it and push it to the server).
    pub saved: Option<OutgoingMessage>,
    /// Files going out with this message, in the order they were added.
    pub attachments: Vec<SubmissionAttachment>,
    /// The attachment ids a reopened draft was loaded with, so closing it
    /// unedited does not save it again.
    pub saved_attachments: Vec<String>,
    /// The "you mentioned an attachment" check has been shown for this send.
    /// A second Send goes through.
    pub attachment_check_shown: bool,
    /// Decoded-on-draw thumbnails for attached pictures, by attachment id.
    /// Built once when a file is added so the view never copies image bytes.
    pub previews: std::collections::HashMap<String, iced::widget::image::Handle>,
}

impl ComposeState {
    pub fn new(account_id: AccountId) -> Self {
        Self {
            id: None,
            account_id,
            to: String::new(),
            cc: String::new(),
            bcc: String::new(),
            subject: String::new(),
            body: text_editor::Content::new(),
            in_reply_to: None,
            references: Vec::new(),
            busy: false,
            notice: None,
            recipient_field: Some(ComposeField::To),
            recipient_caret: 0,
            recipient_generation: 0,
            recipient_suggestions: None,
            pending_selection: None,
            delivery: DeliveryState::Unknown,
            delivery_generation: 0,
            show_cc_bcc: false,
            saved: None,
            attachments: Vec::new(),
            saved_attachments: Vec::new(),
            attachment_check_shown: false,
            previews: Default::default(),
        }
    }

    pub fn from_message(message: OutgoingMessage, id: Option<OutboxId>) -> Self {
        let mut state = Self {
            id,
            account_id: message.account_id,
            to: addresses_to_field(&message.to),
            cc: addresses_to_field(&message.cc),
            bcc: addresses_to_field(&message.bcc),
            subject: message.subject,
            body: text_editor::Content::with_text(&message.body),
            in_reply_to: message.in_reply_to,
            references: message.references,
            busy: false,
            notice: None,
            recipient_field: Some(ComposeField::To),
            recipient_caret: 0,
            recipient_generation: 0,
            recipient_suggestions: None,
            pending_selection: None,
            delivery: DeliveryState::Unknown,
            delivery_generation: 0,
            show_cc_bcc: false,
            saved: None,
            attachments: Vec::new(),
            saved_attachments: Vec::new(),
            attachment_check_shown: false,
            previews: Default::default(),
        };
        if state.id.is_some() {
            // Compare later edits against the round-tripped form, so field
            // formatting alone never counts as a change.
            state.saved = state.outgoing().ok();
        }
        state
    }

    /// Load a seed's attachments. They count as already saved for a reopened
    /// draft, so closing it untouched does not re-save it.
    pub fn with_attachments(mut self, attachments: Vec<SubmissionAttachment>) -> Self {
        if self.id.is_some() {
            self.saved_attachments = attachments.iter().map(|part| part.id.clone()).collect();
        }
        for part in &attachments {
            if let Some(handle) = preview_handle(part) {
                self.previews.insert(part.id.clone(), handle);
            }
        }
        self.attachments = attachments;
        self
    }

    /// Whether this is a reopened draft nobody has changed.
    pub fn is_unchanged_draft(&self) -> bool {
        self.id.is_some()
            && self.saved_attachments.len() == self.attachments.len()
            && self
                .saved_attachments
                .iter()
                .zip(&self.attachments)
                .all(|(saved, current)| saved == &current.id)
            && self
                .saved
                .as_ref()
                .is_some_and(|saved| self.outgoing().ok().as_ref() == Some(saved))
    }

    pub fn apply_field(&mut self, field: ComposeField, value: String) {
        match field {
            ComposeField::To => self.to = value,
            ComposeField::Cc => self.cc = value,
            ComposeField::Bcc => self.bcc = value,
            ComposeField::Subject => self.subject = value,
        }
        if field.is_recipient() {
            self.recipient_field = Some(field);
            let length = self.field_value(field).len();
            self.recipient_caret = floor_char_boundary(self.field_value(field), length);
        } else {
            self.recipient_field = None;
        }
        // Any edit invalidates results for the previous text. The caret event
        // that follows the input event schedules the replacement request.
        self.invalidate_recipient_suggestions();
        if field.is_recipient() {
            self.delivery = DeliveryState::Unknown;
            self.delivery_generation = self.delivery_generation.wrapping_add(1);
        }
        self.notice = None;
    }

    /// Start one debounced delivery-preview request. Returns the generation and
    /// message when the recipient fields parse; an incomplete address leaves the
    /// preview hidden until the next edit.
    pub fn begin_delivery_check(&mut self) -> Option<(u64, OutgoingMessage)> {
        self.delivery_generation = self.delivery_generation.wrapping_add(1);
        let generation = self.delivery_generation;
        match self.outgoing() {
            Ok(message) if !message.recipients().is_empty() => {
                self.delivery = DeliveryState::Checking;
                Some((generation, message))
            }
            _ => {
                self.delivery = DeliveryState::Unknown;
                None
            }
        }
    }

    /// Apply a preview only if no later edit superseded it.
    pub fn apply_delivery(
        &mut self,
        generation: u64,
        result: Result<DeliveryPreview, DeliveryPreviewError>,
    ) -> bool {
        if generation != self.delivery_generation {
            return false;
        }
        self.delivery = match result {
            Ok(preview) => DeliveryState::Ready(preview),
            // Only a provider policy refusal is actionable and blocks Send. A
            // network/key-lookup failure is not evidence of a policy problem:
            // leave delivery unknown and let submit re-check and fail closed.
            Err(error) if error.blocks_send => DeliveryState::Blocked(error.message),
            Err(_) => DeliveryState::Unknown,
        };
        true
    }

    /// The policy error that must keep Send disabled, if any.
    pub fn blocked_delivery(&self) -> Option<&str> {
        match &self.delivery {
            DeliveryState::Blocked(error) => Some(error.as_str()),
            _ => None,
        }
    }

    /// Whether the Cc and Bcc lines show: asked for, or already filled
    /// (a reply-all or a reopened draft).
    pub fn shows_cc_bcc(&self) -> bool {
        self.show_cc_bcc || !self.cc.trim().is_empty() || !self.bcc.trim().is_empty()
    }

    pub(crate) fn field_value(&self, field: ComposeField) -> &str {
        match field {
            ComposeField::To => &self.to,
            ComposeField::Cc => &self.cc,
            ComposeField::Bcc => &self.bcc,
            ComposeField::Subject => &self.subject,
        }
    }

    pub(crate) fn set_field_value(&mut self, field: ComposeField, value: String) {
        match field {
            ComposeField::To => self.to = value,
            ComposeField::Cc => self.cc = value,
            ComposeField::Bcc => self.bcc = value,
            ComposeField::Subject => self.subject = value,
        }
    }

    /// Update the recipient caret reported by the scoped text field wrapper.
    /// The offset is always snapped down to a UTF-8 character boundary so no
    /// later token slice can panic.
    pub fn set_recipient_caret(&mut self, field: ComposeField, caret: usize) {
        if !field.is_recipient() {
            self.recipient_field = None;
            return;
        }
        self.recipient_field = Some(field);
        self.recipient_caret = floor_char_boundary(self.field_value(field), caret);
    }

    /// Drop any current results and start a new request generation. The
    /// returned key is `None` when the caret is not inside a usable token, in
    /// which case no debounce or API work should be scheduled.
    pub fn begin_recipient_query(&mut self) -> Option<RecipientRequestKey> {
        self.recipient_generation = self.recipient_generation.wrapping_add(1);
        self.recipient_suggestions = None;
        self.recipient_request(self.recipient_caret)
    }

    pub(crate) fn invalidate_recipient_suggestions(&mut self) {
        self.recipient_generation = self.recipient_generation.wrapping_add(1);
        self.recipient_suggestions = None;
    }

    /// Describe the token around `caret` for the active recipient field. The
    /// token boundary is the next unquoted/unbracketed comma or semicolon, so
    /// a completed recipient never participates in the replacement range.
    pub fn recipient_request(&self, caret: usize) -> Option<RecipientRequestKey> {
        let field = self.recipient_field?;
        if !field.is_recipient() {
            return None;
        }
        let text = self.field_value(field);
        let caret = floor_char_boundary(text, caret);
        let (token_start, token_end) = active_recipient_token(text, caret)?;
        let query = text[token_start..token_end].trim().to_string();
        if !query_valid(&query) {
            return None;
        }
        Some(RecipientRequestKey {
            generation: self.recipient_generation,
            account_id: self.account_id.clone(),
            field,
            token_start,
            token_end,
            query,
        })
    }

    /// Whether a response carries the still-active request identity.
    pub fn is_current_recipient_request(&self, key: &RecipientRequestKey) -> bool {
        key.generation == self.recipient_generation
            && key.account_id == self.account_id
            && self.recipient_field == Some(key.field)
            && self.recipient_key_matches_text(key)
    }

    /// The key's byte span must still exist in the active field and still hold
    /// exactly the query that produced it. This rejects a result after the text
    /// changed even if a caller did not advance the generation explicitly.
    pub(crate) fn recipient_key_matches_text(&self, key: &RecipientRequestKey) -> bool {
        let text = self.field_value(key.field);
        let span_intact = key.token_start <= key.token_end
            && key.token_end <= text.len()
            && text.is_char_boundary(key.token_start)
            && text.is_char_boundary(key.token_end)
            && text[key.token_start..key.token_end] == key.query;
        // The stored span must still be the whole active token. Comparing only
        // the query bytes misses drift that extends the token (`gra` -> `grac`),
        // so re-scan from the token end and require identical boundaries.
        span_intact
            && active_recipient_token(text, key.token_end) == Some((key.token_start, key.token_end))
    }

    /// Accept a local result page. Returns `false` for any stale or empty
    /// request so callers can ignore late responses safely.
    pub fn apply_suggestions(
        &mut self,
        key: RecipientRequestKey,
        suggestions: Vec<RecipientSuggestion>,
    ) -> bool {
        if !self.is_current_recipient_request(&key) {
            return false;
        }
        self.recipient_suggestions = Some(RecipientSuggestionList {
            key,
            items: suggestions,
            selected: 0,
        });
        true
    }

    /// The key of the visible suggestion list, if it has any rows.
    pub fn active_suggestion_key(&self) -> Option<&RecipientRequestKey> {
        let list = self.recipient_suggestions.as_ref()?;
        if list.items.is_empty() || !self.is_current_recipient_request(&list.key) {
            return None;
        }
        Some(&list.key)
    }

    pub fn selected_suggestion_index(&self) -> Option<usize> {
        let list = self.recipient_suggestions.as_ref()?;
        if list.items.is_empty() {
            return None;
        }
        Some(list.selected.min(list.items.len() - 1))
    }

    /// Highlight a row from an arrow key; indexes are clamped so wrap-around
    /// behavior stays in the screen rather than the widget.
    pub fn highlight_suggestion(&mut self, key: &RecipientRequestKey, index: usize) -> bool {
        if !self.is_current_recipient_request(key) {
            return false;
        }
        let Some(list) = self.recipient_suggestions.as_mut() else {
            return false;
        };
        if &list.key != key || list.items.is_empty() {
            return false;
        }
        list.selected = index.min(list.items.len() - 1);
        true
    }

    /// Escape/Back: hide the current list without inserting or recording
    /// anything. Bumping the generation also rejects any in-flight response.
    pub fn dismiss_suggestions(&mut self, key: &RecipientRequestKey) -> bool {
        let matches = self
            .recipient_suggestions
            .as_ref()
            .is_some_and(|list| &list.key == key)
            && self.is_current_recipient_request(key);
        if !matches {
            return false;
        }
        self.invalidate_recipient_suggestions();
        true
    }

    /// Focus moved away from every recipient field (e.g. into the message
    /// body). Drop the list and mark that no recipient field is active so a
    /// stale panel neither lingers nor intercepts later navigation. The
    /// generation bump rejects in-flight responses too.
    pub fn recipient_focus_lost(&mut self) {
        self.recipient_field = None;
        self.invalidate_recipient_suggestions();
    }

    /// Resolve a choice message against the list that is current *now*.
    /// Touch supplies the tapped row; keyboard Enter supplies `None` and gets
    /// the currently highlighted row, so an ArrowDown and Enter batched from
    /// one view do not accept the stale row the view was built with.
    pub fn choose_suggestion(
        &mut self,
        key: &RecipientRequestKey,
        index: Option<usize>,
    ) -> Result<Address, String> {
        let index = index
            .or_else(|| self.selected_suggestion_index())
            .ok_or_else(|| "No recipient suggestions are available.".to_string())?;
        self.accept_suggestion(key, index)
    }

    /// Replace only the active token with the explicitly chosen address. No
    /// completed recipient and no other field is touched. The address is left
    /// in `pending_selection` for the update loop to record exactly once.
    pub fn accept_suggestion(
        &mut self,
        key: &RecipientRequestKey,
        index: usize,
    ) -> Result<Address, String> {
        if !self.is_current_recipient_request(key) {
            return Err("This recipient suggestion is no longer current.".to_string());
        }
        let list = self
            .recipient_suggestions
            .as_ref()
            .filter(|list| &list.key == key)
            .ok_or_else(|| "No recipient suggestions are available.".to_string())?;
        let selected = list
            .items
            .get(index)
            .cloned()
            .ok_or_else(|| "That recipient suggestion is no longer available.".to_string())?;

        let field = key.field;
        let text = self.field_value(field).to_string();
        let start = floor_char_boundary(&text, key.token_start);
        let end = floor_char_boundary(&text, key.token_end);
        if start > end || end > text.len() {
            return Err("The recipient token is no longer valid.".to_string());
        }

        let replacement = selected.address.to_header_string();
        let rest = &text[end..];
        // At the end of the field, leave a separator ready for the next
        // recipient. In the middle, the existing separator is already there.
        let (rest, separator) = if rest.trim().is_empty() {
            ("", ", ")
        } else {
            (rest, "")
        };
        let updated = format!("{}{replacement}{separator}{rest}", &text[..start]);
        self.set_field_value(field, updated);
        self.recipient_field = Some(field);
        self.recipient_caret = start + replacement.len() + separator.len();
        self.recipient_generation = self.recipient_generation.wrapping_add(1);
        self.recipient_suggestions = None;
        self.pending_selection = Some(selected.address.clone());
        Ok(selected.address)
    }

    /// Take the address that an explicit acceptance asked to record.
    pub fn take_pending_selection(&mut self) -> Option<Address> {
        self.pending_selection.take()
    }

    /// Whether the form holds no user content worth keeping. Used when closing
    /// the surface: an empty form closes immediately, a non-empty one is saved
    /// as a draft first.
    pub fn is_empty(&self) -> bool {
        self.to.trim().is_empty()
            && self.cc.trim().is_empty()
            && self.bcc.trim().is_empty()
            && self.subject.trim().is_empty()
            && self.body.text().trim().is_empty()
            && self.attachments.is_empty()
    }

    /// The combined size of the attached files.
    pub fn attachment_bytes(&self) -> u64 {
        self.attachments
            .iter()
            .map(|part| part.bytes.len() as u64)
            .sum()
    }

    /// Add files the user picked or dropped. Files that cannot be read, or that
    /// would push the message past the hard cap, are skipped with a notice that
    /// names each one; the rest are still attached.
    pub fn add_attachments(&mut self, files: Vec<Result<SubmissionAttachment, String>>) {
        let mut problems = Vec::new();
        for file in files {
            match file {
                Ok(part) => {
                    let size = part.bytes.len() as u64;
                    if self.attachment_bytes() + size > MAX_SUBMISSION_ATTACHMENT_BYTES {
                        problems.push(format!(
                            "{} was not attached: the files would be over the 25 MB limit.",
                            part.filename
                        ));
                    } else {
                        if let Some(handle) = preview_handle(&part) {
                            self.previews.insert(part.id.clone(), handle);
                        }
                        self.attachments.push(part);
                    }
                }
                Err(error) => problems.push(error),
            }
        }
        self.attachment_check_shown = false;
        self.notice = (!problems.is_empty()).then(|| problems.join(" "));
    }

    pub fn remove_attachment(&mut self, id: &str) {
        self.attachments.retain(|part| part.id != id);
        self.previews.remove(id);
        self.attachment_check_shown = false;
        self.notice = None;
    }

    /// A heads-up shown while the attached files are close to what providers
    /// accept.
    pub fn attachment_size_warning(&self) -> Option<String> {
        (self.attachment_bytes() > ATTACHMENT_WARN_BYTES).then(|| {
            format!(
                "{} attached. Many mail servers refuse messages over about 25 MB, and sending adds roughly a third on top of the files.",
                components::format_size(self.attachment_bytes())
            )
        })
    }

    /// Whether the text promises an attachment that is not there. Quoted lines
    /// (`>`) are the other person's words and never count.
    pub fn forgot_attachment(&self) -> bool {
        if !self.attachments.is_empty() {
            return false;
        }
        let text = self.body.text();
        let own: String = text
            .lines()
            .filter(|line| !line.trim_start().starts_with('>'))
            .collect::<Vec<_>>()
            .join("\n");
        let own = format!("{} {}", self.subject, own).to_lowercase();
        own.split(|character: char| !character.is_alphanumeric())
            .any(|word| ATTACHMENT_WORDS.contains(&word))
    }

    /// Validate the recipient fields and turn the form into the core's message.
    /// Empty Cc/Bcc are fine; send-time MIME generation enforces at least one
    /// recipient because drafts may legitimately have none.
    pub fn outgoing(&self) -> Result<OutgoingMessage, String> {
        Ok(OutgoingMessage {
            account_id: self.account_id.clone(),
            to: parse_addresses(&self.to)?,
            cc: parse_addresses(&self.cc)?,
            bcc: parse_addresses(&self.bcc)?,
            subject: self.subject.trim().to_string(),
            body: self.body.text(),
            in_reply_to: self.in_reply_to.clone(),
            references: self.references.clone(),
        })
    }

    pub(crate) fn title(&self) -> &'static str {
        if self.id.is_some() {
            "Draft"
        } else if self.in_reply_to.is_some() {
            "Reply"
        } else if self
            .subject
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("fwd:")
        {
            "Forward"
        } else {
            "New message"
        }
    }
}

/// Pictures bigger than this attach fine but get no thumbnail, so decoding
/// one never stalls the composer.
pub(crate) const PREVIEW_MAX_BYTES: usize = 8 * 1024 * 1024;

/// A thumbnail source for an attached picture the renderer can decode.
pub(crate) fn preview_handle(part: &SubmissionAttachment) -> Option<iced::widget::image::Handle> {
    let decodable = matches!(
        part.content_type.as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    );
    (decodable && part.bytes.len() <= PREVIEW_MAX_BYTES)
        .then(|| iced::widget::image::Handle::from_bytes(part.bytes.clone()))
}

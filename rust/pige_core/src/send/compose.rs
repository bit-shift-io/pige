//! Reply/forward helpers and raw MIME generation.
//!
//! v1 sends plain text only. The same bytes are used for SMTP submission and
//! the best-effort IMAP APPEND to Sent, so the stored copy is byte-identical to
//! what went over the wire.

use std::str::FromStr;

use lettre::Message;
use lettre::message::header::{ContentDisposition, ContentId, ContentType, MIME_VERSION_1_0};
use lettre::message::{Mailbox, MultiPart, SinglePart};

use crate::account::{Account, AccountId};
use crate::mail::{Address, AttachmentDisposition, MessageHeader, sender_display};
use crate::providers::SubmissionAttachment;

use super::OutgoingMessage;

/// A failure while turning a compose form into an RFC 5322 message.
#[derive(Debug, thiserror::Error)]
pub enum ComposeError {
    #[error("invalid address {address:?}: {reason}")]
    Address { address: String, reason: String },
    #[error("message has no recipients")]
    NoRecipients,
    #[error("could not build message: {0}")]
    Build(String),
}

/// `Re: <subject>`, without stacking a second prefix on an existing reply.
pub fn reply_subject(subject: &str) -> String {
    let trimmed = subject.trim();
    if has_prefix(trimmed, &["re:"]) {
        trimmed.to_string()
    } else {
        format!("Re: {trimmed}")
    }
}

/// `Fwd: <subject>`, accepting the common `Fw:` spelling as already forwarded.
pub fn forward_subject(subject: &str) -> String {
    let trimmed = subject.trim();
    if has_prefix(trimmed, &["fwd:", "fw:"]) {
        trimmed.to_string()
    } else {
        format!("Fwd: {trimmed}")
    }
}

fn has_prefix(value: &str, prefixes: &[&str]) -> bool {
    let lower = value.to_ascii_lowercase();
    prefixes.iter().any(|prefix| lower.starts_with(prefix))
}

/// Quote every line of an earlier message under a standard attribution line.
///
/// The timestamp is in the machine's local time with its UTC offset
/// (`YYYY-MM-DD HH:MM +HH:MM`), so it reads naturally and stays unambiguous
/// for recipients elsewhere.
pub fn quote_body(sender: &str, date: i64, body: &str) -> String {
    quote_body_at(sender, date, body, local_offset_seconds(date))
}

/// [`quote_body`] with an explicit UTC offset in seconds.
pub fn quote_body_at(sender: &str, date: i64, body: &str, offset: i32) -> String {
    let sender = sender.trim();
    let sender = if sender.is_empty() {
        "Unknown sender"
    } else {
        sender
    };
    let mut quote = format!("On {}, {sender} wrote:\n", format_quote_date(date, offset));

    let mut any = false;
    for line in body.lines() {
        quote.push_str("> ");
        quote.push_str(line);
        quote.push('\n');
        any = true;
    }
    if !any {
        quote.push_str("> \n");
    }
    // Callers append the quote after their own text; drop the final newline so
    // an empty compose body gets one blank separator, not two.
    if quote.ends_with('\n') {
        quote.pop();
    }
    quote
}

/// The local zone's offset from UTC at `date`, honouring daylight saving.
fn local_offset_seconds(date: i64) -> i32 {
    use chrono::{Local, Offset, TimeZone};
    match Local.timestamp_opt(date, 0) {
        chrono::LocalResult::Single(time) | chrono::LocalResult::Ambiguous(time, _) => {
            time.offset().fix().local_minus_utc()
        }
        chrono::LocalResult::None => 0,
    }
}

fn format_quote_date(date: i64, offset: i32) -> String {
    let local = date.max(0) + i64::from(offset);
    let days = local.div_euclid(86_400);
    let seconds = local.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let zone = if offset == 0 {
        "UTC".to_string()
    } else {
        let sign = if offset < 0 { '-' } else { '+' };
        let magnitude = offset.unsigned_abs();
        format!(
            "{sign}{:02}:{:02}",
            magnitude / 3_600,
            (magnitude % 3_600) / 60
        )
    };
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} {zone}",
        seconds / 3_600,
        (seconds % 3_600) / 60
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to Gregorian date.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    (year + i64::from(month <= 2), month as u32, day as u32)
}

/// A new message from a `mailto:` URL (RFC 6068): the path's addresses and
/// any `to`, `cc`, `bcc`, `subject` and `body` fields. Other fields, such as
/// `in-reply-to` or arbitrary headers, are ignored. `None` when the URL is
/// not a mailto URL.
pub fn mailto_message(account_id: &AccountId, url: &str) -> Option<OutgoingMessage> {
    let url = url.trim();
    let scheme = url.get(..7)?;
    if !scheme.eq_ignore_ascii_case("mailto:") {
        return None;
    }
    let rest = &url[7..];
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut message = OutgoingMessage {
        account_id: account_id.clone(),
        to: mailto_addresses(&percent_decode(path)),
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: String::new(),
        body: String::new(),
        in_reply_to: None,
        references: Vec::new(),
    };
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decode(value);
        match key.to_ascii_lowercase().as_str() {
            "to" => message.to.extend(mailto_addresses(&value)),
            "cc" => message.cc.extend(mailto_addresses(&value)),
            "bcc" => message.bcc.extend(mailto_addresses(&value)),
            "subject" => message.subject = value,
            "body" => message.body = value.replace("\r\n", "\n"),
            _ => {}
        }
    }
    Some(message)
}

fn mailto_addresses(value: &str) -> Vec<Address> {
    value
        .split(',')
        .map(str::trim)
        .filter(|email| email.contains('@') && !email.contains(char::is_whitespace))
        .map(|email| Address {
            name: None,
            email: email.to_string(),
        })
        .collect()
}

/// Decode `%XX` escapes (UTF-8). `+` stays a plus sign, as RFC 6068 says.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = value.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Build a reply to the newest message in a conversation. The sender is the
/// recipient unless the message came from this account, in which case the
/// original recipients are used so replying to one's own Sent copy still works.
pub fn reply_message(account: &Account, header: &MessageHeader, body: &str) -> OutgoingMessage {
    let self_email = normalized(&account.email);
    let to = reply_targets(header, &self_email);
    reply_with(account, header, body, to, Vec::new())
}

/// Build a reply to everyone: the sender (or their `Reply-To`) in To, plus
/// every other To and Cc recipient, without the account's own address and
/// without duplicates. Recipients of the original To stay in To and its Cc
/// stays in Cc.
pub fn reply_all_message(account: &Account, header: &MessageHeader, body: &str) -> OutgoingMessage {
    let self_email = normalized(&account.email);
    let mut seen = std::collections::HashSet::new();
    seen.insert(self_email.clone());
    let mut keep = |address: &Address| seen.insert(normalized(&address.email));

    let mut to: Vec<Address> = reply_targets(header, &self_email)
        .into_iter()
        .filter(|address| keep(address))
        .collect();
    to.extend(header.to.iter().filter(|address| keep(address)).cloned());
    let cc: Vec<Address> = header
        .cc
        .iter()
        .filter(|address| keep(address))
        .cloned()
        .collect();
    reply_with(account, header, body, to, cc)
}

fn normalized(email: &str) -> String {
    email.trim().to_ascii_lowercase()
}

/// Who a reply goes to: `Reply-To` when the sender set it, otherwise `From`.
/// A message the account sent itself replies to its original recipients.
fn reply_targets(header: &MessageHeader, self_email: &str) -> Vec<Address> {
    let source = if header.reply_to.is_empty() {
        &header.from
    } else {
        &header.reply_to
    };
    let to: Vec<Address> = source
        .iter()
        .filter(|address| normalized(&address.email) != self_email)
        .cloned()
        .collect();
    if !to.is_empty() {
        return to;
    }
    header
        .to
        .iter()
        .filter(|address| normalized(&address.email) != self_email)
        .cloned()
        .collect()
}

fn reply_with(
    account: &Account,
    header: &MessageHeader,
    body: &str,
    to: Vec<Address>,
    cc: Vec<Address>,
) -> OutgoingMessage {
    let mut references = header.references.clone();
    if let Some(message_id) = &header.message_id
        && !references.iter().any(|reference| reference == message_id)
    {
        references.push(message_id.clone());
    }

    OutgoingMessage {
        account_id: account.id.clone(),
        to,
        cc,
        bcc: Vec::new(),
        subject: reply_subject(&header.subject),
        body: format!(
            "\n\n{}",
            quote_body(&sender_display(&header.from), header.date, body)
        ),
        in_reply_to: header.message_id.clone(),
        references,
    }
}

/// Build a forward: no recipient is guessed, the subject is prefixed once, and
/// the original text is quoted beneath a blank line for the user to add context.
pub fn forward_message(account: &Account, header: &MessageHeader, body: &str) -> OutgoingMessage {
    OutgoingMessage {
        account_id: account.id.clone(),
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: forward_subject(&header.subject),
        body: format!(
            "\n\n{}",
            quote_body(&sender_display(&header.from), header.date, body)
        ),
        in_reply_to: None,
        references: Vec::new(),
    }
}

/// Render a compose form into RFC 5322 bytes with UTF-8 plain text, encoded
/// headers, a Date and Message-ID, and reply headers when present.
///
/// Bcc recipients are added to the SMTP envelope but deliberately *not* to the
/// formatted headers: the same bytes go to every recipient, so a Bcc header
/// would disclose the blind recipients to To/Cc.
pub fn build_mime(from: &Address, message: &OutgoingMessage) -> Result<Vec<u8>, ComposeError> {
    build_mime_with_parts(from, message, &[])
}

/// Render a compose form with optional structured MIME parts.
///
/// The existing plain-text compose UI passes an empty slice, which produces
/// byte-for-byte the same shape as [`build_mime`]. Provider submissions that
/// carry structured parts get a `multipart/mixed` body while keeping the Bcc
/// envelope rule: recipients go into the envelope, never a header.
pub fn build_mime_with_parts(
    from: &Address,
    message: &OutgoingMessage,
    attachments: &[SubmissionAttachment],
) -> Result<Vec<u8>, ComposeError> {
    build_mime_inner(from, message, attachments, None, false, true)
}

/// Render the bytes offered to a provider whose API derives the envelope from
/// the RFC 5322 headers (the Gmail `messages.send` and draft paths).
///
/// Unlike [`build_mime_with_parts`], the `Bcc` header is kept: the provider
/// needs it to deliver blind recipients. Gmail processes and strips that header
/// from the copies it delivers, so a To/Cc recipient never sees it. The caller
/// supplies a stable Message-ID so a retry reuses the same operation evidence.
pub fn build_mime_with_parts_for_api(
    from: &Address,
    message: &OutgoingMessage,
    attachments: &[SubmissionAttachment],
    message_id: &str,
) -> Result<Vec<u8>, ComposeError> {
    build_mime_inner(from, message, attachments, Some(message_id), true, true)
}

/// Render the bytes stored in a provider's Drafts folder.
///
/// A draft differs from a submission in two deliberate ways: it may have no
/// recipients yet (a compose window is saved before anyone is addressed), and
/// the `Bcc` header is kept, because the draft is private to the user and they
/// need their own blind recipients back when they reopen it. `message_id` pins
/// the RFC 5322 identity across edits so every push replaces the same provider
/// draft; `None` lets a first save generate one.
pub fn build_mime_for_draft(
    from: &Address,
    message: &OutgoingMessage,
    attachments: &[SubmissionAttachment],
    message_id: Option<&str>,
) -> Result<Vec<u8>, ComposeError> {
    build_mime_inner(from, message, attachments, message_id, true, false)
}

fn build_mime_inner(
    from: &Address,
    message: &OutgoingMessage,
    attachments: &[SubmissionAttachment],
    message_id: Option<&str>,
    keep_bcc: bool,
    require_recipients: bool,
) -> Result<Vec<u8>, ComposeError> {
    let recipient_count = message.to.len() + message.cc.len() + message.bcc.len();
    if require_recipients && recipient_count == 0 {
        return Err(ComposeError::NoRecipients);
    }

    let from_mailbox = mailbox(from)?;
    let domain = from
        .email
        .rsplit_once('@')
        .map(|(_, domain)| domain)
        .filter(|domain| !domain.is_empty())
        .unwrap_or("localhost");

    let mut builder = Message::builder()
        .from(from_mailbox)
        .date_now()
        .message_id(Some(
            message_id
                .map(str::to_string)
                .unwrap_or_else(|| format!("<{}@{domain}>", uuid::Uuid::new_v4())),
        ))
        .header(MIME_VERSION_1_0)
        .subject(message.subject.clone());

    for address in &message.to {
        builder = builder.to(mailbox(address)?);
    }
    for address in &message.cc {
        builder = builder.cc(mailbox(address)?);
    }
    for address in &message.bcc {
        builder = builder.bcc(mailbox(address)?);
    }

    if let Some(in_reply_to) = &message.in_reply_to {
        builder = builder.in_reply_to(in_reply_to.clone());
    }
    if !message.references.is_empty() {
        builder = builder.references(message.references.join(" "));
    }
    if keep_bcc {
        builder = builder.keep_bcc();
    }

    let formatted = if attachments.is_empty() {
        builder
            .header(ContentType::TEXT_PLAIN)
            .body(message.body.clone())
    } else {
        let mut multipart = MultiPart::mixed().singlepart(SinglePart::plain(message.body.clone()));
        for attachment in attachments {
            let content_type = ContentType::parse(&attachment.content_type)
                .unwrap_or_else(|_| ContentType::parse("application/octet-stream").unwrap());
            let disposition = match attachment.disposition {
                AttachmentDisposition::Inline => {
                    ContentDisposition::inline_with_name(&attachment.filename)
                }
                AttachmentDisposition::Attachment => {
                    ContentDisposition::attachment(&attachment.filename)
                }
            };
            let mut part = SinglePart::builder()
                .header(content_type)
                .header(disposition);
            if let Some(content_id) = &attachment.content_id {
                let content_id = content_id.trim();
                // RFC 2045 Content-ID is an angle-bracketed address; accept a
                // bare id from callers and normalize it once for every path.
                let content_id = if content_id.starts_with('<') && content_id.ends_with('>') {
                    content_id.to_string()
                } else {
                    format!("<{content_id}>")
                };
                part = part.header(ContentId::from(content_id));
            }
            multipart = multipart.singlepart(part.body(attachment.bytes.clone()));
        }
        builder.multipart(multipart)
    }
    .map_err(|error| ComposeError::Build(error.to_string()))?;
    Ok(formatted.formatted())
}

/// Extract the RFC 5322 `Message-ID` from prepared bytes, if present.
///
/// Used by adapters to prove a Sent APPEND already happened before retrying an
/// ambiguous copy operation.
pub fn raw_message_id(raw: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?;
    for line in text.lines() {
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("message-id") {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Rebuild a plain-text compose message from stored RFC 5322 bytes.
///
/// The pull half of draft sync uses this to turn a provider's stored bytes
/// back into an editable compose message: headers decode through the same
/// parser the reader uses, and the body keeps the plain-text compose posture
/// (an HTML-only body is reduced to its visible text). Returns `None` for
/// bytes without a plausible header block.
pub(crate) fn message_from_raw(account_id: &AccountId, raw: &[u8]) -> Option<OutgoingMessage> {
    let header = crate::mail::parse::parse_header_block(raw).ok()?;
    let (html, plain) = crate::mail::parse::body_parts(raw);
    let body = plain
        .or_else(|| html.as_deref().map(mail_parser::html_to_text))
        .unwrap_or_default();
    Some(OutgoingMessage {
        account_id: account_id.clone(),
        to: header.to,
        cc: header.cc,
        bcc: header.bcc,
        subject: header.subject,
        body,
        in_reply_to: header.in_reply_to,
        references: header.references,
    })
}

fn mailbox(address: &Address) -> Result<Mailbox, ComposeError> {
    let email =
        lettre::Address::from_str(address.email.trim()).map_err(|error| ComposeError::Address {
            address: address.email.clone(),
            reason: error.to_string(),
        })?;
    let name = address
        .name
        .as_ref()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty());
    Ok(Mailbox::new(name, email))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_of_empty_body_still_has_a_quoted_line() {
        assert_eq!(
            quote_body_at("Ada", 1_772_960_400, "x", 37_800)
                .lines()
                .next(),
            Some("On 2026-03-08 19:30 +10:30, Ada wrote:")
        );
        assert_eq!(
            quote_body_at("Ada", 1_772_960_400, "x", -18_000)
                .lines()
                .next(),
            Some("On 2026-03-08 04:00 -05:00, Ada wrote:")
        );
        let account = AccountId("acct".to_string());
        let message = mailto_message(
            &account,
            "MAILTO:a@x.example,b@y.example?cc=c%40z.example&subject=Hi%20there&body=line1%0D%0Aline2&x-evil=1",
        )
        .unwrap();
        let to: Vec<_> = message.to.iter().map(|a| a.email.as_str()).collect();
        assert_eq!(to, ["a@x.example", "b@y.example"]);
        assert_eq!(message.cc[0].email, "c@z.example");
        assert_eq!(message.subject, "Hi there");
        assert_eq!(message.body, "line1\nline2");
        assert!(mailto_message(&account, "https://x.example").is_none());
        let quote = quote_body("Ada", 0, "");
        assert!(quote.ends_with("> "));
        assert!(quote.contains("Ada wrote:"));
    }

    #[test]
    fn quote_keeps_blank_lines_quoted() {
        let quote = quote_body("Ada", 0, "one\n\ntwo");
        assert!(quote.contains("> one\n> \n> two"));
    }

    #[test]
    fn prefix_checks_ignore_case_and_whitespace() {
        assert_eq!(reply_subject("  re: hello  "), "re: hello");
        assert_eq!(forward_subject("Fw: hello"), "Fw: hello");
        assert_eq!(forward_subject("hello"), "Fwd: hello");
    }

    fn address(email: &str) -> Address {
        Address {
            name: None,
            email: email.to_string(),
        }
    }

    fn me() -> Account {
        Account {
            id: AccountId("me".to_string()),
            label: "Me".to_string(),
            email: "Me@Example.com".to_string(),
            display_name: "Me".to_string(),
            backend: crate::account::MailBackend::proton(None),
            contact_sources: Vec::new(),
            sort_order: 0,
            color: None,
        }
    }

    fn header() -> MessageHeader {
        MessageHeader {
            message_id: Some("<m1@x>".to_string()),
            in_reply_to: None,
            references: Vec::new(),
            subject: "Plans".to_string(),
            from: vec![address("ada@x.com")],
            to: vec![address("me@example.com"), address("bob@x.com")],
            cc: vec![address("cy@x.com"), address("BOB@x.com")],
            reply_to: Vec::new(),
            bcc: Vec::new(),
            date: 0,
            size: 0,
        }
    }

    fn emails(addresses: &[Address]) -> Vec<&str> {
        addresses.iter().map(|a| a.email.as_str()).collect()
    }

    #[test]
    fn reply_goes_to_reply_to_when_set() {
        let mut header = header();
        header.reply_to = vec![address("list@x.com")];
        let reply = reply_message(&me(), &header, "hi");
        assert_eq!(emails(&reply.to), ["list@x.com"]);
        assert!(reply.cc.is_empty());
    }

    #[test]
    fn reply_all_keeps_everyone_but_me_once() {
        let reply = reply_all_message(&me(), &header(), "hi");
        assert_eq!(emails(&reply.to), ["ada@x.com", "bob@x.com"]);
        assert_eq!(emails(&reply.cc), ["cy@x.com"]);
        assert_eq!(reply.subject, "Re: Plans");
        assert_eq!(reply.in_reply_to.as_deref(), Some("<m1@x>"));
    }
}

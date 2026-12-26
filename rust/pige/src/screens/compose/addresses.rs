//! Parsing and validating recipient address text.

use pige_core::mail::Address;

pub(crate) fn addresses_to_field(addresses: &[Address]) -> String {
    addresses
        .iter()
        .map(Address::to_header_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Snap a byte offset down to the nearest UTF-8 character boundary. The caret
/// adapter converts grapheme positions from Iced into byte offsets, but a
/// stale or platform-supplied index must never make a token slice panic.
pub(crate) fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// The trimmed span of the comma/semicolon-separated recipient segment that
/// contains `caret`. Quoted names and angle-bracket addresses may contain
/// separators and are kept whole, exactly like `split_addresses`.
pub(crate) fn active_recipient_token(text: &str, caret: usize) -> Option<(usize, usize)> {
    let caret = floor_char_boundary(text, caret);
    let mut segment_start = 0usize;
    let mut quoted = false;
    let mut angled = false;
    let mut escaped = false;

    let token_in_segment = |start: usize, end: usize| -> Option<(usize, usize)> {
        let segment = &text[start..end];
        let leading = segment.len() - segment.trim_start().len();
        let token_start = start + leading;
        let token_end = start + segment.trim_end().len();
        if token_start >= token_end {
            return None;
        }
        // A caret in the leading whitespace after a separator is not inside a
        // token; a caret after the trimmed text (including a typed trailing
        // space) still belongs to the token so name queries stay useful.
        if caret < token_start || caret > end {
            return None;
        }
        Some((token_start, token_end))
    };

    for (index, character) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '<' if !quoted => angled = true,
            '>' if !quoted => angled = false,
            ',' | ';' if !quoted && !angled => {
                if let Some(span) = token_in_segment(segment_start, index) {
                    return Some(span);
                }
                segment_start = index + character.len_utf8();
            }
            _ => {}
        }
    }
    token_in_segment(segment_start, text.len())
}

/// Empty, whitespace-only, and control-character tokens cannot produce a
/// useful local lookup.
pub(crate) fn query_valid(query: &str) -> bool {
    !query.is_empty()
        && !query.chars().any(char::is_control)
        && query.chars().any(|character| !character.is_whitespace())
}

/// Parse comma/semicolon-separated recipient fields. Names may be quoted and
/// contain separators when they sit inside quotes or angle brackets.
pub fn parse_addresses(input: &str) -> Result<Vec<Address>, String> {
    let mut addresses = Vec::new();
    for part in split_addresses(input) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (name, email) = match (part.rfind('<'), part.ends_with('>')) {
            (Some(start), true) => (
                Some(unescape_name(part[..start].trim().trim_matches('"'))),
                part[start + 1..part.len() - 1].trim(),
            ),
            _ => (None, part),
        };
        let email = email.trim();
        validate_email(email)?;
        let name = name.filter(|name| !name.is_empty());
        addresses.push(Address::new(name, email));
    }
    Ok(addresses)
}

pub(crate) fn split_addresses(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut angled = false;
    let mut escaped = false;
    for character in input.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        match character {
            '\\' if quoted => {
                current.push(character);
                escaped = true;
            }
            '"' => {
                quoted = !quoted;
                current.push(character);
            }
            '<' if !quoted => {
                angled = true;
                current.push(character);
            }
            '>' if !quoted => {
                angled = false;
                current.push(character);
            }
            ',' | ';' if !quoted && !angled => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(character),
        }
    }
    parts.push(current);
    parts
}

pub(crate) fn unescape_name(name: &str) -> String {
    name.replace("\\\"", "\"").replace("\\\\", "\\")
}

pub(crate) fn validate_email(email: &str) -> Result<(), String> {
    if email.is_empty() {
        return Err("Recipient email is required".to_string());
    }
    if email.chars().any(char::is_whitespace) {
        return Err(format!("Invalid recipient address: {email}"));
    }
    let Some((local, domain)) = email.split_once('@') else {
        return Err(format!("Invalid recipient address: {email}"));
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return Err(format!("Invalid recipient address: {email}"));
    }
    Ok(())
}

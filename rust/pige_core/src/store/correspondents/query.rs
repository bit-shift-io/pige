//! Candidate lookup helpers: prefix drive selection and the signal queries.

use rusqlite::types::Value;
use rusqlite::{OptionalExtension, StatementStatus, params};

use crate::account::AccountId;
use crate::contacts::rank::{OTHER_CONTACT_KIND, RecipientCandidate, prefix_upper_bound};
use crate::contacts::types::{AddressKey, ObservationTrust};
use crate::mail::Address;

use super::super::StoreError;
use super::*;

/// How one account's prefix branch should be executed.
pub(crate) enum PrefixDrive {
    /// The rank-index scan is the right plan (broad or short prefix).
    Rank,
    /// Drive from this token's prefix because it matches a small bounded set.
    Token(usize),
    /// At least one query token has no matches, so the prefix branch is empty.
    NoMatches,
}

/// Tokens whose prefixes match at most this many rows are cheap enough to drive
/// the lookup. Bigger ranges use the rank-index scan, which stops at the cap.
pub(crate) const PREFIX_DRIVE_LIMIT: usize = 4_096;

/// One- and two-character prefixes are common while typing, so they probe a
/// smaller range. A short prefix matching within this bound is still selective
/// enough to drive from `recipient_tokens_token`; above it almost every row
/// matches and the rank-index scan is cheaper.
pub(crate) const SHORT_PREFIX_DRIVE_LIMIT: usize = 256;

/// Pick the cheapest bounded prefix strategy without scanning an unbounded
/// token range. Each probe stops after its limit + 1 rows, so even a broad
/// token costs bounded index work. Very short tokens use the smaller
/// [`SHORT_PREFIX_DRIVE_LIMIT`] probe: a broad one- or two-character prefix
/// stays on the historical rank-index plan, while a rare short prefix (for
/// example a single contact whose name starts with a distinctive two-character
/// pair) is driven from the token index instead of scanning the rank order.
pub(crate) fn choose_prefix_drive(
    conn: &rusqlite::Connection,
    account: &str,
    tokens: &[String],
) -> Result<(PrefixDrive, i64), StoreError> {
    if tokens.is_empty() {
        return Ok((PrefixDrive::NoMatches, 0));
    }
    // A pathological number of query words is cheaper to answer with the
    // rank-index scan than with one bounded probe per word.
    if tokens.len() > 8 {
        return Ok((PrefixDrive::Rank, 0));
    }

    let mut steps = 0i64;
    let mut exact_one = None;

    // First pass: detect any token with no matches and any token that matches
    // exactly one projection row. A unique token is automatically the most
    // selective drive, so the common selective query stops after two rows per
    // token instead of probing every prefix up to the large bound.
    for (index, token) in tokens.iter().enumerate() {
        let (count, probe_steps) = probe_prefix(conn, account, token, 2)?;
        steps += probe_steps;
        if count == 0 {
            return Ok((PrefixDrive::NoMatches, steps));
        }
        if count == 1 && exact_one.is_none() {
            exact_one = Some(index);
        }
    }
    if let Some(index) = exact_one {
        return Ok((PrefixDrive::Token(index), steps));
    }

    // Second pass: find the rarest token whose bounded range fits its drive
    // limit. If even the rarest fitting prefix is too large, use the rank index
    // scan, which stops at the result cap instead of sorting the range.
    let mut best: Option<(usize, usize)> = None;
    for (index, token) in tokens.iter().enumerate() {
        let limit = if token.chars().count() <= 2 {
            SHORT_PREFIX_DRIVE_LIMIT
        } else {
            PREFIX_DRIVE_LIMIT
        };
        let (count, probe_steps) = probe_prefix(conn, account, token, limit as i64 + 1)?;
        steps += probe_steps;
        if count == 0 {
            return Ok((PrefixDrive::NoMatches, steps));
        }
        if count <= limit && best.is_none_or(|(_, best_count)| count < best_count) {
            best = Some((index, count));
        }
    }

    match best {
        Some((index, _)) => Ok((PrefixDrive::Token(index), steps)),
        None => Ok((PrefixDrive::Rank, steps)),
    }
}

/// Count one token's prefix range, stopping at `limit`. A fresh statement is
/// used so `VmStep` reports this probe rather than a cached statement's total.
pub(crate) fn probe_prefix(
    conn: &rusqlite::Connection,
    account: &str,
    token: &str,
    limit: i64,
) -> Result<(usize, i64), StoreError> {
    let mut statement = conn.prepare(
        "SELECT 1 FROM recipient_tokens INDEXED BY recipient_tokens_token
         WHERE account_id = ?1 AND token >= ?2 AND token < ?3
         LIMIT ?4",
    )?;
    let mut count = 0usize;
    {
        let mut rows =
            statement.query(params![account, token, prefix_upper_bound(token), limit])?;
        while rows.next()?.is_some() {
            count += 1;
        }
    }
    Ok((
        count,
        i64::from(statement.get_status(StatementStatus::VmStep)),
    ))
}

pub(crate) fn store_account_ids(conn: &rusqlite::Connection) -> Result<Vec<String>, StoreError> {
    let mut statement = conn.prepare("SELECT id FROM accounts ORDER BY id")?;
    let mut rows = statement.query([])?;
    let mut accounts = Vec::new();
    while let Some(row) = rows.next()? {
        accounts.push(row.get(0)?);
    }
    Ok(accounts)
}

pub(crate) fn candidate_from_row(
    row: &rusqlite::Row<'_>,
) -> Result<RecipientCandidate, StoreError> {
    let email: String = row.get(2)?;
    let display_name: Option<String> = row.get(3)?;
    let last_seen: i64 = row.get(10)?;
    let frequency: i64 = row.get(11)?;
    Ok(RecipientCandidate {
        account: AccountId(row.get(0)?),
        key: AddressKey(row.get(1)?),
        address: Address::new(display_name, email),
        saved: row.get::<_, i64>(4)? != 0,
        other: row.get::<_, i64>(5)? != 0,
        outgoing: row.get::<_, i64>(6)? != 0,
        selected: row.get::<_, i64>(7)? != 0,
        incoming: row.get::<_, i64>(8)? != 0,
        low_trust_only: row.get::<_, i64>(9)? != 0,
        last_seen,
        frequency: frequency.max(0) as u32,
    })
}

pub(crate) fn recipient_query_values(
    account: &str,
    folded_query: &str,
    tokens: &[String],
    cap: usize,
) -> Vec<Value> {
    let mut values = Vec::with_capacity(tokens.len() * 2 + 3);
    values.push(Value::Text(account.to_string()));
    values.push(Value::Text(folded_query.to_string()));
    for token in tokens {
        values.push(Value::Text(token.clone()));
        values.push(Value::Text(crate::contacts::rank::prefix_upper_bound(
            token,
        )));
    }
    values.push(Value::Integer(cap as i64));
    values
}

/// Contact rows visible for one account/address, split by source kind.
#[derive(Debug, Default)]
pub(crate) struct ContactSignals {
    pub(crate) saved: bool,
    pub(crate) other: bool,
    pub(crate) saved_name: Option<String>,
    pub(crate) saved_email: Option<String>,
    pub(crate) other_name: Option<String>,
    pub(crate) other_email: Option<String>,
}

/// Deliberate/incoming provenance for one account/address.
#[derive(Debug, Default)]
pub(crate) struct EvidenceSignals {
    pub(crate) selected: bool,
    pub(crate) outgoing: bool,
    pub(crate) incoming: bool,
}

pub(crate) fn learned_address_on(
    conn: &rusqlite::Connection,
    account: &AccountId,
    key: &AddressKey,
) -> Result<Option<LearnedAddress>, StoreError> {
    conn.query_row(
        "SELECT address_key, email, display_name, trust, outgoing, last_seen, evidence_count
         FROM contact_addresses
         WHERE account_id = ?1 AND address_key = ?2",
        params![account.0, key.0],
        learned_from_row,
    )
    .optional()
    .map_err(StoreError::from)
}

pub(crate) fn contact_signals_on(
    conn: &rusqlite::Connection,
    account: &AccountId,
    key: &AddressKey,
) -> Result<ContactSignals, StoreError> {
    let mut statement = conn.prepare(
        "SELECT ce.email, ce.display_name, COALESCE(cs.kind, 'saved')
         FROM contact_emails ce
         LEFT JOIN contact_sources cs
           ON cs.account_id = ce.account_id AND cs.source_id = ce.source_id
         WHERE ce.account_id = ?1 AND ce.address_key = ?2
         ORDER BY ce.source_id, ce.remote_contact_id, ce.email",
    )?;
    let mut rows = statement.query(params![account.0, key.0])?;
    let mut signals = ContactSignals::default();
    while let Some(row) = rows.next()? {
        let email: String = row.get(0)?;
        let name: Option<String> = row.get(1)?;
        let kind: String = row.get(2)?;
        if kind.eq_ignore_ascii_case(OTHER_CONTACT_KIND) {
            signals.other = true;
            if signals.other_email.is_none() {
                signals.other_email = Some(email);
            }
            if signals.other_name.is_none()
                && let Some(name) = name.filter(|name| !name.trim().is_empty())
            {
                signals.other_name = Some(name);
            }
        } else {
            signals.saved = true;
            if signals.saved_email.is_none() {
                signals.saved_email = Some(email);
            }
            if signals.saved_name.is_none()
                && let Some(name) = name.filter(|name| !name.trim().is_empty())
            {
                signals.saved_name = Some(name);
            }
        }
    }
    Ok(signals)
}

pub(crate) fn evidence_signals_on(
    conn: &rusqlite::Connection,
    account: &AccountId,
    key: &AddressKey,
) -> Result<EvidenceSignals, StoreError> {
    let mut statement = conn.prepare(
        "SELECT ce.origin, ea.trust
         FROM evidence_addresses ea
         JOIN correspondence_evidence ce
           ON ce.account_id = ea.account_id AND ce.evidence_id = ea.evidence_id
         WHERE ea.account_id = ?1 AND ea.address_key = ?2",
    )?;
    let mut rows = statement.query(params![account.0, key.0])?;
    let mut signals = EvidenceSignals::default();
    while let Some(row) = rows.next()? {
        let origin: String = row.get(0)?;
        let trust: String = row.get(1)?;
        match origin.as_str() {
            "selection" => signals.selected = true,
            "accepted_send" => signals.outgoing = true,
            "existing_cache" | "history" | "live_arrival"
                if trust != ObservationTrust::SpamOrTrash.as_str() =>
            {
                signals.incoming = true;
            }
            _ => {}
        }
    }
    Ok(signals)
}

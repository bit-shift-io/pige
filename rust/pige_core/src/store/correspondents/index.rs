//! The denormalised recipient index: refresh, write, delete and rebuild.

use std::collections::BTreeMap;

use rusqlite::params;

use crate::account::AccountId;
use crate::contacts::rank::{MAX_FREQUENCY, OTHER_CONTACT_KIND, recipient_search_tokens};
use crate::contacts::types::{AddressKey, ObservationTrust};
use crate::mail::Address;

use super::super::StoreError;
use super::*;

/// Recompute one address's projection row and token set from its durable
/// contact and evidence rows. Called inside the caller's write transaction.
pub(crate) fn refresh_recipient_index_in(
    conn: &rusqlite::Connection,
    account: &AccountId,
    key: &AddressKey,
) -> Result<(), StoreError> {
    let learned = learned_address_on(conn, account, key)?;
    let contact = contact_signals_on(conn, account, key)?;
    let evidence = evidence_signals_on(conn, account, key)?;
    write_recipient_index_in(conn, account, key, learned.as_ref(), &contact, &evidence)
}

pub(crate) fn write_recipient_index_in(
    conn: &rusqlite::Connection,
    account: &AccountId,
    key: &AddressKey,
    learned: Option<&LearnedAddress>,
    contact: &ContactSignals,
    evidence: &EvidenceSignals,
) -> Result<(), StoreError> {
    if learned.is_none() && !contact.saved && !contact.other {
        delete_recipient_index_in(conn, account, key)?;
        return Ok(());
    }

    let email = contact
        .saved_email
        .clone()
        .or_else(|| contact.other_email.clone())
        .or_else(|| learned.map(|learned| learned.address.email.clone()));
    let Some(email) = email else {
        delete_recipient_index_in(conn, account, key)?;
        return Ok(());
    };
    let display_name = contact
        .saved_name
        .clone()
        .or_else(|| contact.other_name.clone())
        .or_else(|| {
            learned.and_then(|learned| {
                learned
                    .address
                    .name
                    .clone()
                    .filter(|name| !name.trim().is_empty())
            })
        });

    let saved = contact.saved;
    let other = contact.other;
    let selected = evidence.selected;
    let outgoing = evidence.outgoing;
    let incoming = evidence.incoming
        || learned.is_some_and(|learned| learned.trust == ObservationTrust::Ordinary);
    let trusted = saved || other || selected || outgoing;
    let low_trust_only =
        !trusted && learned.is_some_and(|learned| learned.trust == ObservationTrust::SpamOrTrash);
    let last_seen = learned.map(|learned| learned.last_seen).unwrap_or(0);
    let frequency = learned
        .map(|learned| learned.evidence_count.min(MAX_FREQUENCY))
        .unwrap_or(0);
    let tier = if outgoing || selected {
        0
    } else if saved {
        1
    } else if other {
        2
    } else {
        3
    };

    conn.prepare_cached(
        "INSERT INTO recipient_index
             (account_id, address_key, email, display_name, email_folded, name_folded,
              saved_contact, other_contact, outgoing, selected, incoming, low_trust_only,
              last_seen, frequency, tier)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT(account_id, address_key) DO UPDATE SET
             email = excluded.email,
             display_name = excluded.display_name,
             email_folded = excluded.email_folded,
             name_folded = excluded.name_folded,
             saved_contact = excluded.saved_contact,
             other_contact = excluded.other_contact,
             outgoing = excluded.outgoing,
             selected = excluded.selected,
             incoming = excluded.incoming,
             low_trust_only = excluded.low_trust_only,
             last_seen = excluded.last_seen,
             frequency = excluded.frequency,
             tier = excluded.tier",
    )?
    .execute(params![
        account.0,
        key.0,
        email,
        display_name,
        email.trim().to_lowercase(),
        display_name.as_deref().unwrap_or("").trim().to_lowercase(),
        bool_int(saved),
        bool_int(other),
        bool_int(outgoing),
        bool_int(selected),
        bool_int(incoming),
        bool_int(low_trust_only),
        last_seen,
        i64::from(frequency),
        i64::from(tier),
    ])?;

    conn.prepare_cached("DELETE FROM recipient_tokens WHERE account_id = ?1 AND address_key = ?2")?
        .execute(params![account.0, key.0])?;
    if !low_trust_only {
        let search = Address::new(display_name, email);
        for token in recipient_search_tokens(&search) {
            conn.prepare_cached(
                "INSERT OR IGNORE INTO recipient_tokens (account_id, address_key, token)
                 VALUES (?1, ?2, ?3)",
            )?
            .execute(params![account.0, key.0, token])?;
        }
    }
    Ok(())
}

pub(crate) fn delete_recipient_index_in(
    conn: &rusqlite::Connection,
    account: &AccountId,
    key: &AddressKey,
) -> Result<(), StoreError> {
    conn.prepare_cached("DELETE FROM recipient_index WHERE account_id = ?1 AND address_key = ?2")?
        .execute(params![account.0, key.0])?;
    conn.prepare_cached("DELETE FROM recipient_tokens WHERE account_id = ?1 AND address_key = ?2")?
        .execute(params![account.0, key.0])?;
    Ok(())
}

/// Rebuild the derived recipient tables for every account. Used after a
/// migration or by repair tooling; ordinary writes refresh only the affected
/// address key.
pub(crate) fn rebuild_recipient_index_in(conn: &rusqlite::Connection) -> Result<(), StoreError> {
    for account in store_account_ids(conn)? {
        rebuild_recipient_index_for_account_in(conn, &AccountId(account))?;
    }
    Ok(())
}

/// Rebuild one account's derived recipient tables from its durable contact and
/// evidence rows. Clearing learning for one account must not churn another
/// account's independent projection.
pub(crate) fn rebuild_recipient_index_for_account_in(
    conn: &rusqlite::Connection,
    account: &AccountId,
) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM recipient_tokens WHERE account_id = ?1",
        [&account.0],
    )?;
    conn.execute(
        "DELETE FROM recipient_index WHERE account_id = ?1",
        [&account.0],
    )?;

    let mut entries: BTreeMap<String, (Option<LearnedAddress>, ContactSignals, EvidenceSignals)> =
        BTreeMap::new();

    {
        let mut statement = conn.prepare(
            "SELECT address_key, email, display_name, trust, outgoing, last_seen, evidence_count
             FROM contact_addresses
             WHERE account_id = ?1",
        )?;
        let mut rows = statement.query([&account.0])?;
        while let Some(row) = rows.next()? {
            let address_key: String = row.get(0)?;
            let display_name: Option<String> = row.get(2)?;
            let trust: String = row.get(3)?;
            let outgoing: i64 = row.get(4)?;
            let last_seen: i64 = row.get(5)?;
            let evidence_count: i64 = row.get(6)?;
            let learned = LearnedAddress {
                key: AddressKey(address_key.clone()),
                address: Address::new(display_name, row.get::<_, String>(1)?),
                evidence_count: evidence_count.max(0) as u32,
                outgoing: outgoing != 0,
                trust: ObservationTrust::from_db(&trust).unwrap_or(ObservationTrust::Ordinary),
                last_seen,
            };
            entries.entry(address_key).or_default().0 = Some(learned);
        }
    }

    {
        let mut statement = conn.prepare(
            "SELECT ce.address_key, ce.email, ce.display_name, COALESCE(cs.kind, 'saved')
             FROM contact_emails ce
             LEFT JOIN contact_sources cs
               ON cs.account_id = ce.account_id AND cs.source_id = ce.source_id
             WHERE ce.account_id = ?1
             ORDER BY ce.address_key, ce.source_id, ce.remote_contact_id",
        )?;
        let mut rows = statement.query([&account.0])?;
        while let Some(row) = rows.next()? {
            let address_key: String = row.get(0)?;
            let email: String = row.get(1)?;
            let name: Option<String> = row.get(2)?;
            let kind: String = row.get(3)?;
            let signals = &mut entries.entry(address_key).or_default().1;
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
    }

    {
        let mut statement = conn.prepare(
            "SELECT ea.address_key,
                    MAX(CASE WHEN ce.origin = 'selection' THEN 1 ELSE 0 END),
                    MAX(CASE WHEN ce.origin = 'accepted_send' THEN 1 ELSE 0 END),
                    MAX(CASE WHEN ce.origin IN ('existing_cache', 'history', 'live_arrival')
                              AND ea.trust <> 'spam_or_trash' THEN 1 ELSE 0 END)
             FROM evidence_addresses ea
             JOIN correspondence_evidence ce
               ON ce.account_id = ea.account_id AND ce.evidence_id = ea.evidence_id
             WHERE ea.account_id = ?1
             GROUP BY ea.address_key",
        )?;
        let mut rows = statement.query([&account.0])?;
        while let Some(row) = rows.next()? {
            let address_key: String = row.get(0)?;
            let signals = &mut entries.entry(address_key).or_default().2;
            signals.selected = row.get::<_, i64>(1)? != 0;
            signals.outgoing = row.get::<_, i64>(2)? != 0;
            signals.incoming = row.get::<_, i64>(3)? != 0;
        }
    }

    for (key, (learned, contact, evidence)) in entries {
        write_recipient_index_in(
            conn,
            account,
            &AddressKey(key),
            learned.as_ref(),
            &contact,
            &evidence,
        )?;
    }
    Ok(())
}

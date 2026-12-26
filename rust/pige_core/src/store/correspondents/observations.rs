//! Recording observed correspondents and recomputing contact addresses.

use std::collections::HashSet;

use rusqlite::{OptionalExtension, params};

use crate::account::AccountId;
use crate::contacts::normalize::normalize_address;
use crate::contacts::types::{
    AddressKey, EvidenceId, LearningOrigin, Observation, ObservationTrust,
};

use super::super::StoreError;
use super::*;

/// Record observations inside a caller-owned transaction. The caller is
/// responsible for the generation fence. Used by history, live sync, and the
/// F9 acceptance transaction so each lands atomically with its other evidence.
pub(crate) fn record_observations_in(
    tx: &rusqlite::Connection,
    account: &AccountId,
    evidence: &EvidenceId,
    origin: LearningOrigin,
    fingerprint: Option<&str>,
    observations: &[Observation],
) -> Result<(), StoreError> {
    let affected =
        record_observations_collect_in(tx, account, evidence, origin, fingerprint, observations)?;
    for key in affected {
        recompute_contact_address_in(tx, account, &key)?;
    }
    Ok(())
}

/// Insert evidence without refreshing the aggregated projection. Returns the
/// affected address keys so a multi-message page can recompute each once.
pub(crate) fn record_observations_collect_in(
    tx: &rusqlite::Connection,
    account: &AccountId,
    evidence: &EvidenceId,
    origin: LearningOrigin,
    fingerprint: Option<&str>,
    observations: &[Observation],
) -> Result<Vec<AddressKey>, StoreError> {
    // Pause is a global stop for every ingestion path. Clear also blocks the
    // two automatic origins even if a future caller bypasses the dedicated
    // history/backfill entry points. A caller inside an already-running
    // transaction (live arrival, accepted send) still commits its own
    // non-learning state, but adds no evidence.
    let controls = learning_state_in(tx, account)?;
    if controls.paused
        || (origin == LearningOrigin::History && controls.history_disabled)
        || (origin == LearningOrigin::ExistingCache && controls.cache_backfill_disabled)
    {
        return Ok(Vec::new());
    }

    // Re-normalize and deduplicate one more time so a caller cannot bypass the
    // pure extractor and smuggle duplicate or invalid rows into the ledger.
    let mut accepted = Vec::new();
    let mut seen = HashSet::new();
    for observation in observations {
        let Ok(key) = normalize_address(&observation.address) else {
            continue;
        };
        if !seen.insert((key.clone(), observation.role)) {
            continue;
        }
        let mut observation = observation.clone();
        observation.key = key;
        accepted.push(observation);
    }
    if accepted.is_empty() {
        return Ok(Vec::new());
    }

    let canonical = canonical_evidence_id(tx, account, evidence, fingerprint)?;
    let observed_at = accepted
        .iter()
        .map(|observation| observation.last_seen)
        .min()
        .unwrap_or(0);
    let last_seen = accepted
        .iter()
        .map(|observation| observation.last_seen)
        .max()
        .unwrap_or(0);
    let fingerprint = fingerprint.filter(|value| !value.is_empty());

    tx.execute(
        "INSERT INTO correspondence_evidence
             (account_id, evidence_id, origin, fingerprint, observed_at, last_seen)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(account_id, evidence_id) DO UPDATE SET
             origin = CASE
                 WHEN (CASE excluded.origin
                     WHEN 'accepted_send' THEN 4
                     WHEN 'selection' THEN 3
                     WHEN 'live_arrival' THEN 2
                     WHEN 'history' THEN 1
                     ELSE 0 END)
                    > (CASE correspondence_evidence.origin
                     WHEN 'accepted_send' THEN 4
                     WHEN 'selection' THEN 3
                     WHEN 'live_arrival' THEN 2
                     WHEN 'history' THEN 1
                     ELSE 0 END)
                 THEN excluded.origin
                 ELSE correspondence_evidence.origin
             END,
             fingerprint = COALESCE(correspondence_evidence.fingerprint, excluded.fingerprint),
             observed_at = MIN(correspondence_evidence.observed_at, excluded.observed_at),
             last_seen = MAX(correspondence_evidence.last_seen, excluded.last_seen)",
        params![
            account.0,
            canonical,
            origin.as_str(),
            fingerprint,
            observed_at,
            last_seen
        ],
    )?;

    let mut affected = Vec::new();
    let mut affected_seen = HashSet::new();
    for observation in &accepted {
        let display_name = observation
            .address
            .name
            .as_deref()
            .filter(|name| !name.is_empty());
        tx.execute(
            "INSERT INTO evidence_addresses
                 (account_id, evidence_id, address_key, role, email, display_name,
                  outgoing, trust, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(account_id, evidence_id, address_key, role) DO UPDATE SET
                 last_seen = MAX(evidence_addresses.last_seen, excluded.last_seen),
                 outgoing = MAX(evidence_addresses.outgoing, excluded.outgoing),
                 display_name = CASE
                     WHEN (CASE excluded.trust
                         WHEN 'deliberate' THEN 2
                         WHEN 'ordinary' THEN 1
                         ELSE 0 END)
                        > (CASE evidence_addresses.trust
                         WHEN 'deliberate' THEN 2
                         WHEN 'ordinary' THEN 1
                         ELSE 0 END)
                     THEN excluded.display_name
                     WHEN (CASE excluded.trust
                         WHEN 'deliberate' THEN 2
                         WHEN 'ordinary' THEN 1
                         ELSE 0 END)
                        = (CASE evidence_addresses.trust
                         WHEN 'deliberate' THEN 2
                         WHEN 'ordinary' THEN 1
                         ELSE 0 END)
                       AND excluded.last_seen >= evidence_addresses.last_seen
                       AND excluded.display_name IS NOT NULL
                       AND excluded.display_name <> ''
                     THEN excluded.display_name
                     ELSE evidence_addresses.display_name
                 END,
                 email = CASE
                     WHEN (CASE excluded.trust
                         WHEN 'deliberate' THEN 2
                         WHEN 'ordinary' THEN 1
                         ELSE 0 END)
                        > (CASE evidence_addresses.trust
                         WHEN 'deliberate' THEN 2
                         WHEN 'ordinary' THEN 1
                         ELSE 0 END)
                     THEN excluded.email
                     WHEN (CASE excluded.trust
                         WHEN 'deliberate' THEN 2
                         WHEN 'ordinary' THEN 1
                         ELSE 0 END)
                        = (CASE evidence_addresses.trust
                         WHEN 'deliberate' THEN 2
                         WHEN 'ordinary' THEN 1
                         ELSE 0 END)
                       AND excluded.last_seen >= evidence_addresses.last_seen
                     THEN excluded.email
                     ELSE evidence_addresses.email
                 END,
                 trust = CASE
                     WHEN (CASE excluded.trust
                         WHEN 'deliberate' THEN 2
                         WHEN 'ordinary' THEN 1
                         ELSE 0 END)
                        > (CASE evidence_addresses.trust
                         WHEN 'deliberate' THEN 2
                         WHEN 'ordinary' THEN 1
                         ELSE 0 END)
                     THEN excluded.trust
                     ELSE evidence_addresses.trust
                 END",
            params![
                account.0,
                canonical,
                observation.key.0,
                observation.role.as_str(),
                observation.address.email,
                display_name,
                bool_int(observation.outgoing),
                observation.trust.as_str(),
                observation.last_seen,
            ],
        )?;
        if affected_seen.insert(observation.key.0.clone()) {
            affected.push(observation.key.clone());
        }
    }

    Ok(affected)
}

pub(crate) fn canonical_evidence_id(
    tx: &rusqlite::Connection,
    account: &AccountId,
    evidence: &EvidenceId,
    fingerprint: Option<&str>,
) -> Result<String, StoreError> {
    // Native identity is primary.
    let exact: Option<String> = tx
        .query_row(
            "SELECT evidence_id FROM correspondence_evidence
             WHERE account_id = ?1 AND evidence_id = ?2",
            params![account.0, evidence.0],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(exact) = exact {
        return Ok(exact);
    }
    // Fingerprint is only a secondary hint; choose the oldest deterministic
    // native identity so every replay of a UID reset/copy converges on it.
    if let Some(fingerprint) = fingerprint.filter(|value| !value.is_empty()) {
        let existing: Option<String> = tx
            .query_row(
                "SELECT evidence_id FROM correspondence_evidence
                 WHERE account_id = ?1 AND fingerprint = ?2
                 ORDER BY evidence_id LIMIT 1",
                params![account.0, fingerprint],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(existing) = existing {
            return Ok(existing);
        }
    }
    Ok(evidence.0.clone())
}

pub(crate) fn recompute_contact_address_in(
    tx: &rusqlite::Connection,
    account: &AccountId,
    key: &AddressKey,
) -> Result<(), StoreError> {
    let mut statement = tx.prepare(
        "SELECT evidence_id, email, display_name, trust, outgoing, last_seen
         FROM evidence_addresses
         WHERE account_id = ?1 AND address_key = ?2
         ORDER BY CASE trust
             WHEN 'deliberate' THEN 2
             WHEN 'ordinary' THEN 1
             ELSE 0 END DESC,
             last_seen DESC,
             evidence_id ASC",
    )?;
    let mut rows = statement.query(params![account.0, key.0])?;

    let mut evidence = HashSet::new();
    let mut email: Option<String> = None;
    let mut display_name: Option<String> = None;
    let mut strongest = ObservationTrust::SpamOrTrash;
    let mut outgoing = false;
    let mut last_seen = 0i64;
    while let Some(row) = rows.next()? {
        let evidence_id: String = row.get(0)?;
        evidence.insert(evidence_id);
        let row_email: String = row.get(1)?;
        let row_name: Option<String> = row.get(2)?;
        let trust: String = row.get(3)?;
        let row_outgoing: i64 = row.get(4)?;
        let row_seen: i64 = row.get(5)?;
        if email.is_none() {
            email = Some(row_email);
        }
        if display_name.is_none()
            && let Some(name) = row_name.filter(|name| !name.is_empty())
        {
            display_name = Some(name);
        }
        if let Some(parsed) = ObservationTrust::from_db(&trust)
            && parsed.rank() > strongest.rank()
        {
            strongest = parsed;
        }
        outgoing |= row_outgoing != 0;
        last_seen = last_seen.max(row_seen);
    }

    let Some(email) = email else {
        tx.execute(
            "DELETE FROM contact_addresses WHERE account_id = ?1 AND address_key = ?2",
            params![account.0, key.0],
        )?;
        refresh_recipient_index_in(tx, account, key)?;
        return Ok(());
    };

    tx.execute(
        "INSERT INTO contact_addresses
             (account_id, address_key, email, display_name, trust, outgoing,
              last_seen, evidence_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(account_id, address_key) DO UPDATE SET
             email = excluded.email,
             display_name = excluded.display_name,
             trust = excluded.trust,
             outgoing = excluded.outgoing,
             last_seen = excluded.last_seen,
             evidence_count = excluded.evidence_count",
        params![
            account.0,
            key.0,
            email,
            display_name,
            strongest.as_str(),
            bool_int(outgoing),
            last_seen,
            evidence.len() as i64,
        ],
    )?;
    refresh_recipient_index_in(tx, account, key)?;
    Ok(())
}

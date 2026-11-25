//! Two-way reconciliation between outbox draft rows and the provider's
//! Drafts store.
//!
//! The outbox row is the source of truth for a draft; the provider copy is a
//! mirror. This module owns both halves of that mirror:
//!
//! - **Push** (`push_draft`, `flush_draft_pushes`): only rows in the `Draft`
//!   lifecycle state are ever pushed. A row that is queued, in flight, or
//!   `Uncertain` is a *submission*, and the no-retry rule for uncertain sends
//!   (see `docs/memory/outbox-uncertain-no-retry.md`) forbids any push keyed
//!   off those states.
//! - **Pull** (`pull_drafts`): the provider's drafts merge into the outbox by
//!   Message-ID. Unknown drafts are imported (already synced, so they are
//!   never pushed back), newer server copies win by provider timestamp unless
//!   the local row is still dirty, and server-deleted drafts remove their
//!   local row. A pull never marks a row it reconciled dirty — echo loops are
//!   the failure mode this module is designed against.
//! - A draft's raw bytes carry its Message-ID. The first push generates and
//!   persists them; later pushes and every merge reuse them so both sides
//!   always talk about the same draft.
//! - A failed push records the error on the row and leaves the row pending.
//!   Pushes and pulls happen once per save and once per sync pass — never in
//!   a retry loop — so an unreachable provider just waits for the next
//!   opportunity.

use std::collections::{HashMap, HashSet};

use crate::account::Account;
use crate::mail::Address;
use crate::providers::{DraftPayload, DraftService, ErrorKind, OperationContext, ProviderDraft};
use crate::store::{Store, StoreError};

use super::SubmissionState;
use super::compose::{build_mime_for_draft, message_from_raw, raw_message_id};
use super::outbox::{DraftSyncState, OutboxEntry};

/// The sender address for `account`'s outgoing messages.
pub(crate) fn sender_address(account: &Account) -> Address {
    Address::new(
        Some(account.display_name.clone()).filter(|name| !name.trim().is_empty()),
        account.email.clone(),
    )
}

/// Build (or reuse) the draft's MIME bytes with a stable Message-ID.
///
/// Returns the bytes only; the caller persists them so the identity survives a
/// restart. A draft that cannot be rendered yet — an empty compose window, an
/// address the mail library refuses — simply stays pending.
pub(crate) fn ensure_draft_raw(
    store: &Store,
    account: &Account,
    entry: &OutboxEntry,
) -> Result<Option<Vec<u8>>, StoreError> {
    // A row pushed before carries usable bytes; keep them so the Message-ID
    // (and therefore the remote identity) never changes.
    if let Some(raw) = &entry.raw
        && raw_message_id(raw).is_some()
    {
        return Ok(Some(raw.clone()));
    }
    // A stored identity without an identifiable Message-ID would push a second
    //, differently-named draft; refuse rather than orphan the old copy.
    if entry.draft.identity().is_some() {
        store.set_outbox_error(
            &entry.id,
            "the draft's stored bytes have no Message-ID to replace its provider copy",
        )?;
        return Ok(None);
    }
    let parts = store.outbox_parts(&entry.id)?;
    match build_mime_for_draft(&sender_address(account), &entry.message, &parts, None) {
        Ok(raw) => {
            store.set_outbox_raw(&entry.id, &raw)?;
            Ok(Some(raw))
        }
        Err(error) => {
            store.set_outbox_error(&entry.id, &error.to_string())?;
            Ok(None)
        }
    }
}

/// Push one draft row to the provider. Returns whether the provider copy now
/// matches the row. Rows that are not drafts are never pushed; a provider
/// failure is recorded on the row and leaves the row pending.
pub async fn push_draft(
    store: &Store,
    account: &Account,
    service: &mut dyn DraftService,
    entry: &OutboxEntry,
    ctx: &OperationContext,
) -> Result<bool, StoreError> {
    // The invariant: a submission is not a draft. A queued, in-flight, or
    // `Uncertain` row must never be pushed to a Drafts folder.
    if entry.state != SubmissionState::Draft {
        return Ok(false);
    }
    let Some(raw) = ensure_draft_raw(store, account, entry)? else {
        return Ok(false);
    };
    let payload = DraftPayload {
        message: entry.message.clone(),
        raw,
    };

    let result = match entry.draft.identity() {
        Some((remote_id, folder)) => {
            let identity = crate::providers::DraftIdentity {
                remote_id: remote_id.to_string(),
                folder: folder.to_string(),
                provider_updated_at: entry.draft.provider_updated_at,
            };
            service.update_draft(&identity, &payload, ctx).await
        }
        None => service.create_draft(&payload, ctx).await,
    };

    match result {
        Ok(identity) => {
            // An edit that landed while this push was in flight must not be
            // marked synced over: the provider copy now holds what this push
            // sent, but the row holds newer content and still owes a push.
            // Re-read and mark only when the row still holds exactly what was
            // pushed — a wall-clock comparison is not enough, because
            // `updated_at` has second resolution.
            let current = store.outbox_entry(&entry.id)?;
            let row_still_holds_the_push = current.as_ref().is_some_and(|current| {
                current.state == SubmissionState::Draft
                    && current.message == payload.message
                    && current.raw.as_deref() == Some(payload.raw.as_slice())
            });
            if !row_still_holds_the_push {
                return Ok(false);
            }
            // The identity carries the provider's own modification time when it
            // has one (IMAP has none); it feeds last-write-wins conflicts.
            store.set_outbox_draft_synced(
                &entry.id,
                &identity.remote_id,
                &identity.folder,
                identity.provider_updated_at,
            )?;
            Ok(true)
        }
        Err(error) => {
            store.set_outbox_error(&entry.id, &error.safe_message)?;
            Ok(false)
        }
    }
}

/// Push every draft row that still owes the provider a create or replace.
/// Called once per save and once per sync pass; a failing provider simply
/// waits for the next pass. Returns how many rows were pushed.
pub async fn flush_draft_pushes(
    store: &Store,
    account: &Account,
    service: &mut dyn DraftService,
    ctx: &OperationContext,
) -> Result<u32, StoreError> {
    let pending = store.outbox_drafts(Some(&account.id))?;
    let mut pushed = 0;
    for entry in pending {
        if !entry.draft.needs_push() {
            continue;
        }
        // A cancelled or expired context must not start new network work.
        if ctx.ensure_active().is_err() {
            break;
        }
        if push_draft(store, account, service, &entry, ctx).await? {
            pushed += 1;
        }
    }
    Ok(pushed)
}

/// Delete every discarded draft still present on the provider, then drop its
/// tombstone.
///
/// Called once per discard (best-effort) and once per sync pass before the
/// pull, so a discard made offline reconciles on reconnect instead of the
/// pull re-importing the still-existing server copy. A failing provider keeps
/// its tombstone for the next pass. Returns how many server copies were
/// confirmed removed.
pub async fn flush_draft_deletes(
    store: &Store,
    account: &Account,
    service: &mut dyn DraftService,
    ctx: &OperationContext,
) -> Result<u32, StoreError> {
    let tombstones = store.draft_tombstones(&account.id)?;
    let mut removed = 0;
    for (remote_id, folder) in tombstones {
        // A cancelled or expired context must not start new network work; the
        // tombstones stay queued for the next pass.
        if ctx.ensure_active().is_err() {
            break;
        }
        let identity = crate::providers::DraftIdentity {
            remote_id: remote_id.clone(),
            folder: folder.clone(),
            provider_updated_at: None,
        };
        // Delete is idempotent at every adapter (absent = success), so an
        // error here is a real provider failure: keep the tombstone queued
        // and leave the rest for the next pass rather than hammering a
        // failing provider.
        match service.delete_draft(&identity, ctx).await {
            Ok(()) => {
                store.remove_draft_tombstone(&account.id, &remote_id, &folder)?;
                removed += 1;
            }
            Err(error) => {
                log::debug!(
                    "draft delete for {} stays queued: {}",
                    account.label,
                    error.safe_message
                );
                return Ok(removed);
            }
        }
    }
    Ok(removed)
}

/// What one pull pass changed, for logging and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DraftPullReport {
    /// Server drafts imported as new local rows.
    pub imported: u32,
    /// Local rows whose content was replaced by a newer server copy.
    pub updated: u32,
    /// Local rows removed because their server copy is gone.
    pub removed: u32,
}

impl DraftPullReport {
    /// Whether the pass changed anything at all.
    pub fn any(&self) -> bool {
        self.imported + self.updated + self.removed > 0
    }
}

/// The merge key both sides of the reconciliation share: the draft's RFC 5322
/// Message-ID. A row without renderable bytes falls back to its stored
/// provider identity, which for IMAP *is* the Message-ID.
fn local_dedup_key(entry: &OutboxEntry) -> Option<String> {
    entry
        .raw
        .as_deref()
        .and_then(raw_message_id)
        .or_else(|| entry.draft.remote_id.clone())
        .filter(|key| !key.is_empty())
}

/// The listing's merge key: the stored Message-ID when the provider reports
/// one, otherwise its own draft id.
fn remote_dedup_key(draft: &ProviderDraft) -> Option<String> {
    draft
        .message_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .or_else(|| Some(draft.identity.remote_id.clone()).filter(|id| !id.trim().is_empty()))
}

/// Whether the server copy is newer than the local row's last known provider
/// state. Only provider timestamps order the two sides — local clocks skew,
/// and a row without a stored timestamp always loses to a timestamped server
/// copy so a stale local identity can never pin an outdated draft.
fn remote_is_newer(remote: Option<i64>, local: Option<i64>) -> bool {
    match (remote, local) {
        (Some(remote), Some(local)) => remote > local,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// Merge the provider's Drafts store into the outbox. Called once per sync
/// pass, after the push pass. The listing is the authority for what exists on
/// the server; content is fetched only for drafts that are new or newer, so a
/// quiet account costs one listing and nothing else.
///
/// Provider failures fail the pass (the next one retries by running again);
/// an `Unsupported` listing means the provider has nothing to pull and is not
/// an error.
pub async fn pull_drafts(
    store: &Store,
    account: &Account,
    service: &mut dyn DraftService,
    ctx: &OperationContext,
) -> Result<DraftPullReport, String> {
    let mut report = DraftPullReport::default();
    let remote = match service.list_drafts(ctx).await {
        Ok(remote) => remote,
        // No listing (or no Drafts folder): nothing to pull, the push half is
        // unaffected.
        Err(error) if error.kind == ErrorKind::Unsupported => return Ok(report),
        Err(error) => return Err(error.safe_message),
    };

    let local = store
        .outbox_drafts(Some(&account.id))
        .map_err(|error| error.to_string())?;
    let mut by_key: HashMap<String, OutboxEntry> = HashMap::new();
    for entry in local {
        if let Some(key) = local_dedup_key(&entry) {
            by_key.insert(key, entry);
        }
    }

    // Every identity the listing accounts for, so a local row is only removed
    // when the server names neither its Message-ID nor its provider id.
    let mut listed_remote_ids: HashSet<String> = HashSet::new();
    let mut listed_message_ids: HashSet<String> = HashSet::new();
    // Every merge key claimed by a local row or an import this pass, so a
    // server holding duplicate copies of one draft (a replace interrupted
    // between append and delete) imports exactly one row.
    let mut claimed: HashSet<String> = by_key.keys().cloned().collect();

    // Discarded identities: their local row is gone by the user's own action,
    // and the server copy lingers only until the delete queue drains. The
    // pull must not read that lag as "a draft to import".
    let discarded: HashSet<(String, String)> = store
        .draft_tombstones(&account.id)
        .map_err(|error| error.to_string())?
        .into_iter()
        .collect();

    for draft in remote {
        if draft.identity.remote_id.trim().is_empty() {
            continue;
        }
        if discarded.contains(&(
            draft.identity.remote_id.clone(),
            draft.identity.folder.clone(),
        )) {
            continue;
        }
        listed_remote_ids.insert(draft.identity.remote_id.clone());
        if let Some(message_id) = &draft.message_id {
            let message_id = message_id.trim();
            if !message_id.is_empty() {
                listed_message_ids.insert(message_id.to_string());
            }
        }
        let Some(key) = remote_dedup_key(&draft) else {
            continue;
        };
        let Some(entry) = by_key.get(&key) else {
            // A server draft pige has never seen: import it, already synced.
            // Only one row per merge key: a server holding duplicate copies of
            // one draft (a replace interrupted between append and delete)
            // imports once, and an earlier import in this pass claims the key.
            if !claimed.insert(key) {
                continue;
            }
            if ctx.ensure_active().is_err() {
                return Ok(report);
            }
            let raw = match service.fetch_draft(&draft.identity, ctx).await {
                Ok(Some(raw)) => raw,
                Ok(None) => continue,
                Err(error) => return Err(error.safe_message),
            };
            let Some(message) = message_from_raw(&account.id, &raw) else {
                continue;
            };
            store
                .import_server_draft(&message, &raw, &draft.identity)
                .map_err(|error| error.to_string())?;
            report.imported += 1;
            continue;
        };
        // A row that still owes its provider a create or replace — never
        // pushed, or edited since — is the local authority. Its own push
        // replaces the server copy, so the pull must not overwrite it.
        if entry.draft.state != Some(DraftSyncState::Synced) {
            continue;
        }
        if !remote_is_newer(
            draft.identity.provider_updated_at,
            entry.draft.provider_updated_at,
        ) {
            continue;
        }
        if ctx.ensure_active().is_err() {
            return Ok(report);
        }
        let raw = match service.fetch_draft(&draft.identity, ctx).await {
            Ok(Some(raw)) => raw,
            Ok(None) => continue,
            Err(error) => return Err(error.safe_message),
        };
        let Some(message) = message_from_raw(&account.id, &raw) else {
            continue;
        };
        // The compare-and-swap inside re-checks `synced`, so an edit that
        // landed while the bytes were in flight wins over this write.
        store
            .apply_pulled_draft(&entry.id, &message, &raw, &draft.identity)
            .map_err(|error| error.to_string())?;
        report.updated += 1;
    }

    // Server-deleted drafts: a synced row whose provider copy the listing no
    // longer names is gone on the server. Rows that still owe a push are
    // never removed — their provider copy was never the authority.
    for entry in by_key.values() {
        if entry.draft.state != Some(DraftSyncState::Synced) {
            continue;
        }
        let Some(remote_id) = &entry.draft.remote_id else {
            continue;
        };
        let still_listed = listed_remote_ids.contains(remote_id)
            || entry
                .raw
                .as_deref()
                .and_then(raw_message_id)
                .is_some_and(|message_id| listed_message_ids.contains(&message_id));
        if !still_listed {
            store
                .delete_outbox(&entry.id)
                .map_err(|error| error.to_string())?;
            report.removed += 1;
        }
    }
    Ok(report)
}

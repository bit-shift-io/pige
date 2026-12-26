//! Switching an account's backend, with rollback and crash-safe intents.

use std::path::Path;

use crate::account::{Account, AccountId};
use crate::auth::{
    AuthenticatedAccount, CredentialSecretRepository, SecretEnvelope, SecretPersistence,
    SecretRepository, StagedSecretRef,
};
use crate::config::{self, ConfigDocument};
use crate::providers::{OperationContext, ProviderError};
use crate::store::{Store, StoreError, SwitchIntent};

use super::super::mailbox::{INTERACTIVE_TIMEOUT, scheduler_message};
use super::super::{CoreEvent, ModelSnapshot, lock_state, not_initialized_message};
use super::*;

/// Switch an existing account to the backend represented by `authenticated`.
///
/// The operation is refused while a submission is pending, cancels every live
/// context for the account, drains the account gate, and then commits through a
/// durable switch intent. Provider-derived mail cache and checkpoints are
/// rebuilt; drafts, the account id, and other local data survive.
pub async fn switch_backend(
    account: &AccountId,
    authenticated: AuthenticatedAccount,
) -> Result<ModelSnapshot, String> {
    if authenticated.account.id != *account {
        return Err(
            "the authenticated account does not match the account being switched".to_string(),
        );
    }

    let (scheduler, ctx, previous, target) = {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| not_initialized_message().to_string())?;
        state.ensure_writable()?;

        let previous = state
            .config_doc
            .accounts
            .iter()
            .find(|candidate| &candidate.id == account)
            .cloned()
            .ok_or_else(|| format!("unknown account {account}"))?;

        if state.store.has_switch_intent(account).map_err(map_store)? {
            return Err("a backend switch for this account is already in progress".to_string());
        }
        let blockers = state
            .store
            .outbox_switch_blockers(account)
            .map_err(map_store)?;
        if !blockers.is_empty() {
            return Err(switch_block_message(&blockers));
        }
        if !state
            .config
            .providers
            .supports(&authenticated.account.provider_id())
        {
            return Err(format!(
                "the `{}` provider is not available in this build",
                authenticated.account.provider_id()
            ));
        }

        let target = merge_target(&previous, &authenticated.account);
        ensure_matching_identity(&previous, &target)?;

        // Cancel every context minted at the old generation before waiting for
        // the account gate. The old generation is fenced durably, so even a
        // worker that ignores cancellation cannot commit.
        state
            .sessions
            .invalidate(account)
            .map_err(|error| error.safe_message)?;
        let ctx = state
            .sessions
            .context(account, INTERACTIVE_TIMEOUT)
            .map_err(|error| error.safe_message)?;

        (state.scheduler.clone(), ctx, previous, target)
    };

    // Drain the gate: any worker that was already inside its remote-read/apply
    // sequence must finish or observe cancellation before the switch commits.
    let credential_ref = authenticated.credential_ref.clone();
    let session_only = authenticated.persistence == SecretPersistence::SessionOnly;
    let account_id = account.clone();
    let commit_ctx = ctx.clone();
    let result = scheduler
        .run_interactive(&ctx, async move {
            commit_switch(
                &account_id,
                &previous,
                &target,
                &commit_ctx,
                &credential_ref,
                session_only,
            )
        })
        .await
        .map_err(scheduler_message)?;
    let (snapshot, sender) = result?;
    let _ = sender.send(CoreEvent::SnapshotChanged);

    Ok(snapshot)
}

/// Synchronous commit performed while the account gate is held. No await may
/// appear in this function: the state lock is only held around SQLite and
/// credential-store writes.
pub(crate) fn commit_switch(
    account: &AccountId,
    previous: &Account,
    target: &Account,
    ctx: &OperationContext,
    credential_ref: &StagedSecretRef,
    session_only: bool,
) -> Result<(ModelSnapshot, tokio::sync::broadcast::Sender<CoreEvent>), String> {
    let mut guard = lock_state();
    let state = guard
        .as_mut()
        .ok_or_else(|| not_initialized_message().to_string())?;

    // Another edit/removal may have landed while we waited for the gate.
    let current = state
        .config_doc
        .accounts
        .iter()
        .find(|candidate| &candidate.id == account)
        .cloned()
        .ok_or_else(|| format!("unknown account {account}"))?;
    if !same_account_config(&current, previous) {
        return Err("the account changed while the backend switch was waiting".to_string());
    }
    if state.store.generation(account).map_err(map_store)? != ctx.generation {
        return Err("the account changed while the backend switch was waiting".to_string());
    }
    let blockers = state
        .store
        .outbox_switch_blockers(account)
        .map_err(map_store)?;
    if !blockers.is_empty() {
        return Err(switch_block_message(&blockers));
    }
    if state.store.has_switch_intent(account).map_err(map_store)? {
        return Err("a backend switch for this account is already in progress".to_string());
    }

    let secrets = CredentialSecretRepository::with_gate(
        state.config.credentials.clone(),
        state.store.clone(),
    );
    let staged = secrets
        .load_staged(credential_ref)
        .map_err(map_secret)?
        .ok_or_else(|| {
            "the authentication candidate is no longer available; start again".to_string()
        })?;

    let previous_envelope = secrets.load(account).map_err(map_secret)?;
    let previous_persistent = secrets
        .load_persistent(account)
        .map_err(map_secret)?
        .is_some();
    let previous_present = previous_envelope.is_some();
    let backup_ref = StagedSecretRef::from_stored_key(&format!("switch_backup_{}", account.0))
        .map_err(map_secret)?;

    state
        .store
        .insert_switch_intent(&SwitchIntent {
            account: account.clone(),
            target: target.clone(),
            previous: previous.clone(),
            credential_ref: credential_ref.as_str().to_string(),
            backup_ref: previous_present.then(|| backup_ref.as_str().to_string()),
            session_only,
            previous_present,
            previous_persistent,
            phase: PHASE_INTENT,
            created_at_ms: now_ms(),
        })
        .map_err(map_store)?;

    if previous_present {
        let previous_secret = previous_envelope
            .as_ref()
            .ok_or_else(|| "the previous credential disappeared".to_string())?;
        if let Err(error) =
            secrets.write_reference(&backup_ref, previous_secret, previous_persistent)
        {
            // The active credential was not touched. Discard the recovery
            // record; if that cleanup fails, keep the intent so the (idempotent)
            // startup sweep can remove it rather than orphaning a backup.
            if let Err(cleanup) =
                cleanup_switch_references(&secrets, &backup_ref, previous_present, credential_ref)
            {
                log::warn!(
                    "keep switch intent after backup failure for {account}: {}",
                    cleanup.safe_message
                );
            } else if let Err(remove) = state.store.remove_switch_intent(account) {
                log::warn!("keep switch intent after backup failure for {account}: {remove}");
            }
            return Err(map_secret(error));
        }
    }

    // The backup stage is confirmed. The active credential has not been touched
    // yet; this state only says a reachable rollback copy exists (or that the
    // account had no credential to copy).
    state
        .store
        .set_switch_intent_phase(account, PHASE_BACKED_UP)
        .map_err(map_store)?;

    let write = if session_only {
        // `get` prefers a persistent entry, so a session-only commit must remove
        // the previous OS secret or the new backend would keep reading it. The
        // rollback backup was written above, so the old credential is not lost
        // if this fails or the process dies between the two writes.
        let cleared = if previous_persistent {
            secrets.delete(account)
        } else {
            Ok(())
        };
        cleared.and_then(|()| secrets.save_session(ctx, &staged))
    } else {
        secrets.save(ctx, &staged)
    };
    if let Err(error) = write {
        return Err(rollback_switch(
            &state.store,
            &secrets,
            account,
            ctx,
            previous_envelope.as_ref(),
            previous_persistent,
            &backup_ref,
            previous_present,
            credential_ref,
            map_secret(error),
        ));
    }

    // The new active credential write returned success. Only now may recovery
    // treat the new credential as active. If the confirmation cannot be
    // recorded, roll back instead of continuing with an unconfirmed write.
    if let Err(error) = state
        .store
        .set_switch_intent_phase(account, PHASE_CREDENTIAL_WRITTEN)
    {
        return Err(rollback_switch(
            &state.store,
            &secrets,
            account,
            ctx,
            previous_envelope.as_ref(),
            previous_persistent,
            &backup_ref,
            previous_present,
            credential_ref,
            map_store(error),
        ));
    }

    // Test-only process death between secret activation and config publication.
    simulated_crash(1)?;

    let mut next = state.config_doc.accounts.clone();
    if let Some(slot) = next.iter_mut().find(|candidate| &candidate.id == account) {
        *slot = target.clone();
    } else {
        return Err(format!("unknown account {account}"));
    }
    if let Err(error) = state.replace_accounts(next) {
        return Err(rollback_switch(
            &state.store,
            &secrets,
            account,
            ctx,
            previous_envelope.as_ref(),
            previous_persistent,
            &backup_ref,
            previous_present,
            credential_ref,
            error,
        ));
    }
    state
        .store
        .set_switch_intent_phase(account, PHASE_CONFIG_WRITTEN)
        .map_err(map_store)?;

    // Test-only process death after the config was published.
    simulated_crash(2)?;

    let backend_changed = previous.backend != target.backend;
    if backend_changed {
        match state.store.clear_provider_cache(account) {
            Ok(files) => {
                for path in files {
                    if let Err(error) = std::fs::remove_file(&path) {
                        log::warn!("remove switched cache file {}: {error}", path.display());
                    }
                }
            }
            Err(error) => {
                // The config and credential pair is already consistent. Leave
                // the intent so startup retries the cache clear instead of
                // pretending the stale provider cache is gone.
                return Err(map_store(error));
            }
        }
    } else {
        for source in replaced_contact_sources(previous, target) {
            state
                .store
                .clear_contact_source_cache(account, &source)
                .map_err(map_store)?;
        }
    }

    // Cache clearing is idempotent; a failure keeps the intent so startup
    // retries it. Record `Completed` only once it returned success.
    if let Err(error) = state
        .store
        .set_switch_intent_phase(account, PHASE_COMPLETED)
    {
        return Err(map_store(error));
    }

    complete_switch_intent(
        &state.store,
        &secrets,
        account,
        &backup_ref,
        previous_present,
        credential_ref,
    )
    .map_err(map_store)?;

    state.capabilities.remove(account);
    state.selected_folder = None;
    state.invalidate_open();
    state.selected_conversation = None;
    state.server_more = None;
    state.conversation_limit = super::super::INITIAL_PAGE;
    state.ensure_selection();
    let sender = state.events.clone();
    Ok((state.build_snapshot(), sender))
}

/// Roll the active credential back after a commit step failed and only discard
/// the recovery record once the old credential is confirmed active again. If
/// the restore fails, the intent, its rollback backup, and the staged candidate
/// are deliberately kept: startup recovery is the only remaining path back to a
/// consistent config/credential pair.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rollback_switch(
    store: &Store,
    secrets: &dyn SecretRepository,
    account: &AccountId,
    ctx: &OperationContext,
    previous: Option<&SecretEnvelope>,
    previous_persistent: bool,
    backup_ref: &StagedSecretRef,
    backup_present: bool,
    credential_ref: &StagedSecretRef,
    original: String,
) -> String {
    if let Err(error) = restore_secret(secrets, ctx, account, previous, previous_persistent) {
        return format!(
            "{original}; the previous credential could not be restored ({}); the switch will be recovered at startup",
            error.safe_message
        );
    }
    // The previous credential is active again. Remove the recovery record
    // *before* discarding the backup: a crash in between can then only orphan a
    // temporary reference for the startup sweep, never leave an intent whose
    // rollback data is already gone.
    match store.remove_switch_intent(account) {
        Ok(()) => {
            if let Err(error) =
                cleanup_switch_references(secrets, backup_ref, backup_present, credential_ref)
            {
                log::warn!(
                    "discard switch references for {account}: {}; the startup sweep will retry",
                    error.safe_message
                );
            }
            original
        }
        Err(error) => format!("{original}; could not clear the switch intent: {error}"),
    }
}

/// Retire a switch whose config/credential pair is already consistent. The
/// intent is removed first; reference cleanup is best effort and retried by the
/// startup orphan sweep, so a crash can never leave an intent without the
/// rollback data a later recovery might need.
pub(crate) fn complete_switch_intent(
    store: &Store,
    secrets: &dyn SecretRepository,
    account: &AccountId,
    backup_ref: &StagedSecretRef,
    backup_present: bool,
    credential_ref: &StagedSecretRef,
) -> Result<(), StoreError> {
    store.remove_switch_intent(account)?;
    if let Err(error) =
        cleanup_switch_references(secrets, backup_ref, backup_present, credential_ref)
    {
        log::warn!(
            "discard switch references for {account}: {}; the startup sweep will retry",
            error.safe_message
        );
    }
    Ok(())
}

pub(crate) fn restore_secret(
    secrets: &dyn SecretRepository,
    ctx: &OperationContext,
    account: &AccountId,
    previous: Option<&SecretEnvelope>,
    persistent: bool,
) -> Result<(), ProviderError> {
    match previous {
        Some(envelope) => {
            if persistent {
                secrets.save(ctx, envelope)
            } else {
                secrets.save_session(ctx, envelope)
            }
        }
        None => secrets.delete(account),
    }
}

pub(crate) fn cleanup_switch_references(
    secrets: &dyn SecretRepository,
    backup_ref: &StagedSecretRef,
    backup_present: bool,
    credential_ref: &StagedSecretRef,
) -> Result<(), ProviderError> {
    let mut first_error = None;
    if backup_present && let Err(error) = secrets.discard_reference(backup_ref) {
        first_error = Some(error);
    }
    if let Err(error) = secrets.discard_staged(credential_ref)
        && first_error.is_none()
    {
        first_error = Some(error);
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Re-authenticating a native account must not silently replace the account's
/// identity with whichever provider user happened to sign in. A mismatch would
/// rewrite the address and leave the provider cache under a credential for a
/// different mailbox, so it is refused before any commit begins.
///
/// Proton account candidates are built from the typed address, so an edited
/// reconnect address is caught here as well. A same-backend Proton reconnect
/// cannot rely on the backend comparison to clear the cache because both sides
/// are `proton(None)`.
pub(crate) fn ensure_matching_identity(previous: &Account, target: &Account) -> Result<(), String> {
    let provider = target.provider_id();
    let provider_name = match provider.as_str() {
        crate::providers::GMAIL_PROVIDER => "Google",
        crate::providers::PROTON_PROVIDER => "Proton",
        _ => return Ok(()),
    };
    let previous_email = previous.email.trim();
    let target_email = target.email.trim();
    if !previous_email.is_empty()
        && !target_email.is_empty()
        && !previous_email.eq_ignore_ascii_case(target_email)
    {
        return Err(format!(
            "the signed-in {provider_name} account ({target_email}) does not match this account ({previous_email}); sign in with {previous_email} or add a separate account"
        ));
    }
    Ok(())
}

pub(crate) fn merge_target(previous: &Account, supplied: &Account) -> Account {
    let same_backend = previous.backend == supplied.backend;
    let mut target = supplied.clone();
    target.id = previous.id.clone();
    target.sort_order = previous.sort_order;
    target.color = previous.color.clone().or_else(|| supplied.color.clone());
    if target.label.trim().is_empty() {
        target.label = previous.label.clone();
    }
    if target.email.trim().is_empty() {
        target.email = previous.email.clone();
    }
    if target.display_name.trim().is_empty() {
        target.display_name = previous.display_name.clone();
    }
    if same_backend {
        // An authentication service may return a provisional account shape for
        // a re-authentication. Never replace working endpoints with placeholders.
        target.backend = previous.backend.clone();
        if target.contact_sources.is_empty() {
            target.contact_sources = previous.contact_sources.clone();
        }
    }
    target
}

pub(crate) fn same_account_config(left: &Account, right: &Account) -> bool {
    left.id == right.id
        && left.label == right.label
        && left.email == right.email
        && left.display_name == right.display_name
        && left.backend == right.backend
        && left.contact_sources == right.contact_sources
        && left.sort_order == right.sort_order
        && left.color == right.color
}

pub(crate) fn replaced_contact_sources(previous: &Account, target: &Account) -> Vec<String> {
    previous
        .contact_sources
        .iter()
        .filter(|old| {
            !target
                .contact_sources
                .iter()
                .any(|new| new.id == old.id && new.provider == old.provider && new.kind == old.kind)
        })
        .map(|source| source.id.as_str().to_string())
        .collect()
}

pub(crate) fn intent_target_applied(current: &Account, intent: &SwitchIntent) -> bool {
    current.label == intent.target.label
        && current.email == intent.target.email
        && current.display_name == intent.target.display_name
        && current.backend == intent.target.backend
        && current.contact_sources == intent.target.contact_sources
}

pub(crate) fn intent_previous_applied(current: &Account, intent: &SwitchIntent) -> bool {
    current.label == intent.previous.label
        && current.email == intent.previous.email
        && current.display_name == intent.previous.display_name
        && current.backend == intent.previous.backend
        && current.contact_sources == intent.previous.contact_sources
}

/// Clear the same provider-derived state as the live commit. A backend change
/// clears the whole provider cache; a same-backend change clears only the
/// contact sources that disappeared.
pub(crate) fn clear_switch_cache(store: &Store, intent: &SwitchIntent) -> Result<(), String> {
    if intent.previous.backend != intent.target.backend {
        match store.clear_provider_cache(&intent.account) {
            Ok(files) => {
                for path in files {
                    if let Err(error) = std::fs::remove_file(&path) {
                        log::warn!("remove switched cache file {}: {error}", path.display());
                    }
                }
                Ok(())
            }
            Err(error) => Err(format!(
                "Could not finish clearing the previous provider cache: {error}"
            )),
        }
    } else {
        for source in replaced_contact_sources(&intent.previous, &intent.target) {
            store
                .clear_contact_source_cache(&intent.account, &source)
                .map_err(|error| {
                    format!("Could not finish clearing a replaced contact source cache: {error}")
                })?;
        }
        Ok(())
    }
}

pub(crate) enum Activation {
    Activated,
    Missing,
}

/// Write the staged authentication candidate to the active entry. `Missing`
/// means the process (or its restart) has already discarded the candidate and it
/// can never be activated again; a store failure is returned so the caller
/// retries instead of guessing.
pub(crate) fn activate_staged_credential(
    secrets: &dyn SecretRepository,
    store: &Store,
    intent: &SwitchIntent,
) -> Result<Activation, ProviderError> {
    let Ok(reference) = StagedSecretRef::from_stored_key(&intent.credential_ref) else {
        return Ok(Activation::Missing);
    };
    let Some(staged) = secrets.load_staged(&reference)? else {
        return Ok(Activation::Missing);
    };
    let ctx = recovery_context(store, &intent.account);
    if intent.session_only {
        secrets.save_session(&ctx, &staged)?;
    } else {
        secrets.save(&ctx, &staged)?;
    }
    Ok(Activation::Activated)
}

pub(crate) enum RestoredCredential {
    Restored,
    BackupMissing,
}

pub(crate) fn restore_intent_credential(
    secrets: &dyn SecretRepository,
    store: &Store,
    intent: &SwitchIntent,
) -> Result<RestoredCredential, ProviderError> {
    if !intent.previous_present {
        secrets.delete(&intent.account)?;
        return Ok(RestoredCredential::Restored);
    }
    let Some(raw) = intent.backup_ref.as_deref() else {
        return Ok(RestoredCredential::BackupMissing);
    };
    let Ok(reference) = StagedSecretRef::from_stored_key(raw) else {
        return Ok(RestoredCredential::BackupMissing);
    };
    let Some(envelope) = secrets.load_staged(&reference)? else {
        return Ok(RestoredCredential::BackupMissing);
    };
    let ctx = recovery_context(store, &intent.account);
    restore_secret(
        secrets,
        &ctx,
        &intent.account,
        Some(&envelope),
        intent.previous_persistent,
    )?;
    Ok(RestoredCredential::Restored)
}

/// Confirm that the target backend has its new credential active. Only a
/// recorded `CredentialWritten` transition (or a successful activation of a
/// still-available staged candidate) counts as confirmation.
pub(crate) fn confirm_target_credential(
    secrets: &dyn SecretRepository,
    store: &Store,
    intent: &SwitchIntent,
) -> Result<bool, ProviderError> {
    if intent.phase >= PHASE_CREDENTIAL_WRITTEN && secrets.load(&intent.account)?.is_some() {
        return Ok(true);
    }
    match activate_staged_credential(secrets, store, intent)? {
        Activation::Activated => {
            store
                .set_switch_intent_phase(&intent.account, PHASE_CREDENTIAL_WRITTEN)
                .map_err(crate::auth::store_error_to_provider)?;
            Ok(true)
        }
        Activation::Missing => Ok(false),
    }
}

/// Put the previous credential back for a config that is known to be the
/// previous shape. A failed restore or delete keeps the intent and (when it
/// exists) the backup so the next start can retry; nothing is silently dropped.
pub(crate) fn settle_previous_credential(
    secrets: &dyn SecretRepository,
    store: &Store,
    intent: &SwitchIntent,
    warnings: &mut Vec<String>,
) -> bool {
    if intent.phase < PHASE_BACKED_UP {
        // No credential write or backup attempt ever started: the active
        // credential is already the previous one.
        return true;
    }
    match restore_intent_credential(secrets, store, intent) {
        Ok(RestoredCredential::Restored) => true,
        Ok(RestoredCredential::BackupMissing) => {
            // No usable backup: remove whatever may be active. Only a successful
            // delete (or a verified absence) proves the old backend is not left
            // paired with a newer credential.
            match secrets.delete(&intent.account) {
                Ok(()) => {
                    warnings.push(
                        "A previous credential backup was no longer available after an interrupted backend switch; sign in again."
                            .to_string(),
                    );
                    true
                }
                Err(error) => {
                    warnings.push(format!(
                        "The credential of an interrupted backend switch could not be cleared ({}); it will be retried at the next start.",
                        error.safe_message
                    ));
                    false
                }
            }
        }
        Err(error) => {
            warnings.push(format!(
                "The previous credential could not be restored ({}); the switch will be retried at the next start.",
                error.safe_message
            ));
            false
        }
    }
}

/// Replace the account shape with the pre-switch one, but only when that write
/// succeeds. `false` keeps the intent so the next start retries.
pub(crate) fn rollback_config_to_previous(
    store: &Store,
    config_path: &Path,
    doc: &mut ConfigDocument,
    index: usize,
    intent: &SwitchIntent,
    warnings: &mut Vec<String>,
) -> bool {
    let mut candidate = doc.clone();
    candidate.accounts[index] = intent.previous.clone();
    if let Err(error) = config::save(config_path, &candidate) {
        warnings.push(format!(
            "Could not restore the previous account setup: {error}"
        ));
        return false;
    }
    *doc = candidate;
    if let Err(error) = store.sync_accounts(&doc.accounts) {
        warnings.push(format!(
            "Could not restore the previous account cache: {error}"
        ));
        return false;
    }
    true
}

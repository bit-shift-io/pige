//! Recovering or discarding interrupted backend switches at startup and restore.

use std::path::Path;
use std::sync::Arc;

use crate::account::{Account, AccountId};
use crate::auth::{CredentialSecretRepository, SecretRepository, StagedSecretRef};
use crate::config::ConfigDocument;
use crate::platform::CredentialStore;
use crate::providers::{OperationContext, ProviderError};
use crate::store::{Store, SwitchIntent};

use super::*;

/// Complete or roll back every interrupted backend switch. Called by
/// [`super::super::init`] after the configuration document is loaded and before the
/// process-wide state is installed.
pub(crate) fn recover_switch_intents(
    store: &Arc<Store>,
    credentials: &Arc<dyn CredentialStore>,
    config_path: &Path,
    doc: &mut ConfigDocument,
) -> Result<Vec<String>, String> {
    let intents = store.switch_intents().map_err(map_store)?;
    if intents.is_empty() {
        return Ok(Vec::new());
    }
    let secrets = CredentialSecretRepository::with_gate(credentials.clone(), store.clone());
    let mut warnings = Vec::new();

    for intent in intents {
        let Some(index) = doc
            .accounts
            .iter()
            .position(|account| account.id == intent.account)
        else {
            // The account is gone; any credential left by the switch must go
            // too. A failed delete keeps the intent so the next start retries.
            match secrets.delete(&intent.account) {
                Ok(()) => finish_recovered_intent(store, &secrets, &intent, &mut warnings),
                Err(error) => warnings.push(format!(
                    "Could not clear the credential of an account removed during an interrupted backend switch ({}); the switch will be retried at the next start.",
                    error.safe_message
                )),
            }
            continue;
        };

        let target_applied;
        let previous_applied;
        let backend_is_target;
        let backend_is_previous;
        {
            let current = &doc.accounts[index];
            target_applied = intent_target_applied(current, &intent);
            previous_applied = intent_previous_applied(current, &intent);
            backend_is_target = current.backend == intent.target.backend;
            backend_is_previous = current.backend == intent.previous.backend;
        }

        if !target_applied && !previous_applied {
            // An unrelated edit landed while the switch was interrupted. Do not
            // overwrite it, but never leave a credential that might belong to
            // the other side of the switch attached to it either.
            warnings.push(
                "The account changed outside an interrupted backend switch; its configuration was left as edited."
                    .to_string(),
            );
            let settle = if backend_is_target {
                match confirm_target_credential(&secrets, store, &intent) {
                    Ok(true) => match clear_switch_cache(store, &intent) {
                        Ok(()) => true,
                        Err(warning) => {
                            warnings.push(warning);
                            false
                        }
                    },
                    Ok(false) => match secrets.delete(&intent.account) {
                        Ok(()) => {
                            warnings.push(
                                "An interrupted switch's credential could not be matched to the edited account; sign in again."
                                    .to_string(),
                            );
                            true
                        }
                        Err(error) => {
                            warnings.push(format!(
                                "An interrupted switch's credential could not be cleared ({}); it will be retried at the next start.",
                                error.safe_message
                            ));
                            false
                        }
                    },
                    Err(error) => {
                        warnings.push(format!(
                            "The interrupted switch's credential could not be verified ({}); it will be retried at the next start.",
                            error.safe_message
                        ));
                        false
                    }
                }
            } else if backend_is_previous {
                settle_previous_credential(&secrets, store, &intent, &mut warnings)
            } else {
                match secrets.delete(&intent.account) {
                    Ok(()) => true,
                    Err(error) => {
                        warnings.push(format!(
                            "An interrupted switch's credential could not be cleared ({}); it will be retried at the next start.",
                            error.safe_message
                        ));
                        false
                    }
                }
            };
            if settle {
                finish_recovered_intent(store, &secrets, &intent, &mut warnings);
            }
            continue;
        }

        // A session-only credential cannot survive a restart, so a published
        // target must be rolled back even though the phase says it was written.
        if target_applied && intent.session_only {
            if !rollback_config_to_previous(store, config_path, doc, index, &intent, &mut warnings)
            {
                continue;
            }
            if !settle_previous_credential(&secrets, store, &intent, &mut warnings) {
                continue;
            }
            finish_recovered_intent(store, &secrets, &intent, &mut warnings);
            continue;
        }

        if target_applied {
            let ready = match confirm_target_credential(&secrets, store, &intent) {
                Ok(ready) => ready,
                Err(error) => {
                    warnings.push(format!(
                        "The new backend credential could not be verified ({}); the switch will be retried at the next start.",
                        error.safe_message
                    ));
                    continue;
                }
            };
            if !ready {
                // The staged candidate is gone and the new credential is not
                // confirmed. Roll the account back rather than pair the target
                // backend with the old credential.
                if !rollback_config_to_previous(
                    store,
                    config_path,
                    doc,
                    index,
                    &intent,
                    &mut warnings,
                ) {
                    continue;
                }
                if !settle_previous_credential(&secrets, store, &intent, &mut warnings) {
                    continue;
                }
                warnings.push(
                    "An interrupted backend switch could not activate its new credential; the previous account setup was restored."
                        .to_string(),
                );
                finish_recovered_intent(store, &secrets, &intent, &mut warnings);
                continue;
            }

            // The config and credential are a matching pair; finish the same
            // cleanup the live commit would have done before dropping the intent.
            if let Err(warning) = clear_switch_cache(store, &intent) {
                warnings.push(warning);
                continue;
            }
            if let Err(error) = store.set_switch_intent_phase(&intent.account, PHASE_COMPLETED) {
                warnings.push(format!(
                    "Could not record a completed interrupted backend switch: {error}"
                ));
                continue;
            }
            finish_recovered_intent(store, &secrets, &intent, &mut warnings);
            continue;
        }

        // The pre-switch configuration is still published: restore its credential.
        if settle_previous_credential(&secrets, store, &intent, &mut warnings) {
            finish_recovered_intent(store, &secrets, &intent, &mut warnings);
        }
    }

    Ok(warnings)
}

pub(crate) fn recovery_context(store: &Store, account: &AccountId) -> OperationContext {
    let generation = store
        .generation(account)
        .unwrap_or(crate::store::INITIAL_GENERATION);
    OperationContext::with_timeout(account.clone(), generation, LIFECYCLE_REFERENCE_TTL)
}

pub(crate) fn cleanup_intent_references(
    secrets: &dyn SecretRepository,
    intent: &SwitchIntent,
) -> Result<(), ProviderError> {
    let mut first_error = None;
    if let Some(raw) = &intent.backup_ref
        && let Ok(reference) = StagedSecretRef::from_stored_key(raw)
        && let Err(error) = secrets.discard_reference(&reference)
        && first_error.is_none()
    {
        first_error = Some(error);
    }
    if let Ok(reference) = StagedSecretRef::from_stored_key(&intent.credential_ref)
        && let Err(error) = secrets.discard_staged(&reference)
        && first_error.is_none()
    {
        first_error = Some(error);
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Remove a recovered intent whose pair is already consistent, *then* discard
/// its temporary references. A crash between the two can only leave an orphaned
/// reference for the startup sweep; it can never leave an intent that needs a
/// backup which was already discarded.
pub(crate) fn finish_recovered_intent(
    store: &Store,
    secrets: &dyn SecretRepository,
    intent: &SwitchIntent,
    warnings: &mut Vec<String>,
) {
    if let Err(error) = store.remove_switch_intent(&intent.account) {
        warnings.push(format!(
            "Could not clear an interrupted backend switch: {error}"
        ));
        return;
    }
    if let Err(error) = cleanup_intent_references(secrets, intent) {
        warnings.push(format!(
            "Temporary switch credentials could not be discarded ({}); the startup orphan sweep will retry.",
            error.safe_message
        ));
    }
}

/// Reconcile every unfinished switch against the account list a restore just
/// installed, then drop the recovery record once the restored backend and the
/// active credential are a pair again.
///
/// This runs *after* the restored document is durable. A crash before this
/// completes still leaves the intent for startup recovery, which makes the same
/// choice. If a credential cannot be made to match, the active credential is
/// removed (forcing re-authentication) rather than pairing a new backend with an
/// old secret; a failed delete keeps the intent for the next start.
pub(crate) fn reconcile_restored_switches(
    store: &Arc<Store>,
    credentials: &Arc<dyn CredentialStore>,
    accounts: &[Account],
) -> Vec<String> {
    let secrets = CredentialSecretRepository::with_gate(credentials.clone(), store.clone());
    let mut warnings = Vec::new();
    let intents = match store.switch_intents() {
        Ok(intents) => intents,
        Err(error) => {
            warnings.push(format!(
                "Could not inspect interrupted backend switches after the restore: {error}"
            ));
            return warnings;
        }
    };
    for intent in intents {
        let Some(restored) = accounts
            .iter()
            .find(|candidate| candidate.id == intent.account)
        else {
            // The restore dropped the account; clear any credential the switch
            // may have left, but only finish once the delete succeeded.
            match secrets.delete(&intent.account) {
                Ok(()) => finish_recovered_intent(store, &secrets, &intent, &mut warnings),
                Err(error) => warnings.push(format!(
                    "A restored-away account's switch credential could not be cleared ({}); it will be retried at the next start.",
                    error.safe_message
                )),
            }
            continue;
        };

        if intent.previous.backend == intent.target.backend {
            // Either credential is semantically valid for the restored account.
            // Still apply the forward cleanup when the restored shape is the
            // target so a replaced contact source is not replayed.
            if intent_target_applied(restored, &intent)
                && let Err(warning) = clear_switch_cache(store, &intent)
            {
                warnings.push(warning);
                continue;
            }
            finish_recovered_intent(store, &secrets, &intent, &mut warnings);
            continue;
        }

        if restored.backend == intent.target.backend {
            // The target backend needs the *new* credential. Never keep the old
            // one merely because a phase says a write was attempted.
            let ready = match confirm_target_credential(&secrets, store, &intent) {
                Ok(ready) => ready,
                Err(error) => {
                    warnings.push(format!(
                        "A restored account's new credential could not be verified ({}); it will be retried at the next start.",
                        error.safe_message
                    ));
                    continue;
                }
            };
            if !ready {
                match secrets.delete(&intent.account) {
                    Ok(()) => {
                        warnings.push(
                            "A restored account could not be paired with its new credential; sign in again."
                                .to_string(),
                        );
                        finish_recovered_intent(store, &secrets, &intent, &mut warnings);
                    }
                    Err(error) => warnings.push(format!(
                        "A restored account's mismatched credential could not be cleared ({}); it will be retried at the next start.",
                        error.safe_message
                    )),
                }
                continue;
            }
            if let Err(warning) = clear_switch_cache(store, &intent) {
                warnings.push(warning);
                continue;
            }
            finish_recovered_intent(store, &secrets, &intent, &mut warnings);
            continue;
        }

        if restored.backend == intent.previous.backend {
            if settle_previous_credential(&secrets, store, &intent, &mut warnings) {
                finish_recovered_intent(store, &secrets, &intent, &mut warnings);
            }
            continue;
        }

        // A third backend cannot be proven to pair with either credential.
        match secrets.delete(&intent.account) {
            Ok(()) => {
                warnings.push(
                    "The restored account uses a different backend than the interrupted switch; sign in again."
                        .to_string(),
                );
                finish_recovered_intent(store, &secrets, &intent, &mut warnings);
            }
            Err(error) => warnings.push(format!(
                "A restored account's switch credential could not be cleared ({}); it will be retried at the next start.",
                error.safe_message
            )),
        }
    }
    warnings
}

pub(crate) fn switch_backup_ref(account: &AccountId) -> Option<StagedSecretRef> {
    StagedSecretRef::from_stored_key(&format!("switch_backup_{}", account.0)).ok()
}

/// Delete a `switch_backup_<account>` reference even when its intent row was
/// already lost. Used by explicit removal/reset paths and the startup sweep.
pub(crate) fn discard_switch_backup(credentials: &Arc<dyn CredentialStore>, account: &AccountId) {
    if let Err(error) = discard_switch_backup_reporting(credentials, account) {
        log::warn!("discard switch rollback credential for {account}: {error}");
    }
}

/// Fallible form used where the caller reports cleanup warnings to the user.
pub(crate) fn discard_switch_backup_reporting(
    credentials: &Arc<dyn CredentialStore>,
    account: &AccountId,
) -> Result<(), String> {
    let Some(reference) = switch_backup_ref(account) else {
        return Ok(());
    };
    let secrets = CredentialSecretRepository::new(credentials.clone());
    secrets
        .discard_reference(&reference)
        .map_err(|error| error.safe_message)
}

/// Remove rollback backups that have no matching switch intent. The secure
/// store cannot be enumerated, so this covers every account id known from the
/// configuration document and the SQLite mirror; an intent that still exists is
/// always left untouched for recovery.
pub(crate) fn sweep_orphaned_switch_references(
    store: &Arc<Store>,
    credentials: &Arc<dyn CredentialStore>,
    accounts: &[Account],
) {
    let mut ids: Vec<AccountId> = accounts.iter().map(|account| account.id.clone()).collect();
    match store.accounts() {
        Ok(stored) => ids.extend(stored.into_iter().map(|account| account.id)),
        Err(error) => log::warn!("list accounts for switch reference sweep: {error}"),
    }
    ids.sort_by(|left, right| left.0.cmp(&right.0));
    ids.dedup();
    for id in ids {
        // On an unknown intent state, keep the reference: a missing backup is
        // worse than a delayed sweep.
        if store.has_switch_intent(&id).unwrap_or(true) {
            continue;
        }
        discard_switch_backup(credentials, &id);
    }
}

/// Discard every unfinished switch and its temporary credentials. Factory reset
/// is an explicit user action that supersedes a crash remnant; leaving a
/// rollback backup behind would leak a protected secret. Cleanup failures are
/// returned as warnings and retried by the normal startup sweep while the
/// account id is still known.
pub(crate) fn discard_pending_switches(
    store: &Arc<Store>,
    credentials: &Arc<dyn CredentialStore>,
) -> Result<Vec<String>, String> {
    let secrets = CredentialSecretRepository::with_gate(credentials.clone(), store.clone());
    let mut warnings = Vec::new();
    for intent in store.switch_intents().map_err(map_store)? {
        if let Err(error) = cleanup_intent_references(&secrets, &intent) {
            warnings.push(format!(
                "A temporary credential from an interrupted backend switch could not be discarded ({}); it will be retried by the startup sweep.",
                error.safe_message
            ));
        }
        store
            .remove_switch_intent(&intent.account)
            .map_err(map_store)?;
    }
    Ok(warnings)
}

/// Discard one account's unfinished switch before an explicit removal.
pub(crate) fn discard_switch_intent(
    store: &Arc<Store>,
    credentials: &Arc<dyn CredentialStore>,
    account: &AccountId,
) -> Result<(), String> {
    let Some(intent) = store.switch_intent(account).map_err(map_store)? else {
        return Ok(());
    };
    let secrets = CredentialSecretRepository::with_gate(credentials.clone(), store.clone());
    if let Err(error) = cleanup_intent_references(&secrets, &intent) {
        log::warn!(
            "discard switch references for {account}: {}",
            error.safe_message
        );
    }
    store.remove_switch_intent(account).map_err(map_store)
}

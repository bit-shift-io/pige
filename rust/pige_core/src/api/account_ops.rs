//! Account administration: add, update, rename, recolour, remove, test, and their stored secrets.

use super::*;

/// Persist an account and its password. The password is written through the
/// platform credential store; the SQLite row contains no secret.
pub async fn add_account(input: AccountInput) -> Result<ModelSnapshot, String> {
    add_account_and_id(input)
        .await
        .map(|(_, snapshot)| snapshot)
}

/// Add an account and return its freshly assigned id alongside the snapshot.
/// Callers that immediately sync the new account use the id instead of
/// guessing from list order, which can tie after a removal.
pub async fn add_account_and_id(input: AccountInput) -> Result<(AccountId, ModelSnapshot), String> {
    add_account_inner(input, false).await
}

/// Add an account whose password can only live for this process. The UI calls
/// this after [`add_account`] fails with
/// [`crate::platform::credentials_unavailable`], and must show a warning that
/// the password will not survive a restart. Nothing is written to SQLite.
pub async fn add_account_with_session(input: AccountInput) -> Result<ModelSnapshot, String> {
    add_account_with_session_and_id(input)
        .await
        .map(|(_, snapshot)| snapshot)
}

/// Session-only counterpart to [`add_account_and_id`].
pub async fn add_account_with_session_and_id(
    input: AccountInput,
) -> Result<(AccountId, ModelSnapshot), String> {
    add_account_inner(input, true).await
}

pub(super) async fn add_account_inner(
    input: AccountInput,
    session_only: bool,
) -> Result<(AccountId, ModelSnapshot), String> {
    input.validate()?;

    let sender;
    let result;
    {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;

        let accounts = state.config_doc.accounts.clone();
        // len() can tie after a removal because sort_order is user-editable
        // data in later tasks. A strict max + 1 keeps new accounts at the end.
        let sort_order = accounts
            .iter()
            .map(|account| account.sort_order)
            .max()
            .map_or(0, |maximum| maximum.saturating_add(1));
        let id = AccountId::new();
        let account = input.clone().into_account(id.clone(), sort_order);
        let target = if session_only {
            SecretTarget::SessionOnly
        } else {
            SecretTarget::Persistent
        };

        set_secret(state, &id, &input.password, target)
            .map_err(|error| format!("store password: {error}"))?;
        let mut next = state.config_doc.accounts.clone();
        next.push(account);
        if let Err(error) = state.replace_accounts(next) {
            if let Err(rollback) = delete_secret(state, &id, target) {
                log::error!(
                    "rollback credential for {id} after account insert failure: {rollback}"
                );
                return Err(format!("{error}; credential rollback failed: {rollback}"));
            }
            return Err(error);
        }

        state.ensure_selection();
        sender = state.events.clone();
        result = (id, state.build_snapshot());
    }

    let _ = sender.send(CoreEvent::SnapshotChanged);
    Ok(result)
}

/// Update an existing account's label, identity, servers, and optionally its
/// password. An empty password keeps the stored secret.
pub async fn update_account(id: &AccountId, input: AccountInput) -> Result<ModelSnapshot, String> {
    update_account_inner(id, input, false).await
}

/// Session-only counterpart to [`update_account`] for machines without Secret
/// Service.
pub async fn update_account_with_session(
    id: &AccountId,
    input: AccountInput,
) -> Result<ModelSnapshot, String> {
    update_account_inner(id, input, true).await
}

pub(super) async fn update_account_inner(
    id: &AccountId,
    input: AccountInput,
    session_only: bool,
) -> Result<ModelSnapshot, String> {
    input.validate_for_edit()?;

    let sender;
    let snapshot;
    {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;

        let existing = state
            .config_doc
            .accounts
            .iter()
            .find(|account| &account.id == id)
            .cloned()
            .ok_or_else(|| format!("unknown account {id}"))?;

        // The legacy form is IMAP-only. Never rewrite a native backend into an
        // IMAP/SMTP account with invented endpoints.
        if existing.imap_smtp().is_none() {
            return Err(
                "this account uses a native backend and cannot be edited as an IMAP/SMTP account"
                    .to_string(),
            );
        }

        let wrote_secret = !input.password.is_empty();
        let target = if session_only {
            SecretTarget::Transient
        } else {
            SecretTarget::Persistent
        };
        let previous_secret = if wrote_secret {
            state.config.credentials.get(id).ok().flatten()
        } else {
            None
        };

        // An account edit changes the configuration that in-flight work was
        // based on. Cancel every old context and durably advance the generation
        // before writing the replacement credential, so a refresh or sync that
        // started earlier can neither continue nor persist its result.
        state
            .sessions
            .invalidate(id)
            .map_err(|error| format!("invalidate account session: {error}"))?;

        if wrote_secret {
            set_secret(state, id, &input.password, target)
                .map_err(|error| format!("store password: {error}"))?;
        }

        let mut account = input.into_account(id.clone(), existing.sort_order);
        // The legacy editor has no contact-source controls yet; an ordinary
        // endpoint/password edit must not silently disable the account's
        // configured sources.
        account.contact_sources = existing.contact_sources.clone();
        // Editing connection details must not silently reset a colour the user
        // picked. Only fall back to the default when the old account had none.
        account.color = existing
            .color
            .clone()
            .or_else(|| Some(default_account_color(existing.sort_order).to_string()));
        let mut next = state.config_doc.accounts.clone();
        if let Some(slot) = next.iter_mut().find(|candidate| &candidate.id == id) {
            *slot = account;
        }
        if let Err(error) = state.replace_accounts(next) {
            if wrote_secret {
                // Restore the secret we replaced. With no previous secret, the
                // newly written one must be removed instead of left orphaned.
                let rollback = match previous_secret {
                    Some(secret) => set_secret(state, id, &secret, target),
                    None => delete_secret(state, id, target),
                };
                if let Err(rollback) = rollback {
                    log::error!(
                        "rollback credential for {id} after account update failure: {rollback}"
                    );
                    return Err(format!("{error}; credential rollback failed: {rollback}"));
                }
            }
            return Err(error);
        }

        state.ensure_selection();
        sender = state.events.clone();
        snapshot = state.build_snapshot();
    }

    let _ = sender.send(CoreEvent::SnapshotChanged);
    Ok(snapshot)
}

/// Change only an account's display label. Labels are presentation data, so
/// this never touches credentials or cached mail.
pub async fn rename_account(id: &AccountId, label: &str) -> Result<ModelSnapshot, String> {
    let label = label.trim();
    if label.is_empty() {
        return Err("Account label is required".to_string());
    }

    let sender;
    let snapshot;
    {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        let mut next = state.config_doc.accounts.clone();
        let account = next
            .iter_mut()
            .find(|account| &account.id == id)
            .ok_or_else(|| format!("unknown account {id}"))?;
        account.label = label.to_string();
        state.replace_accounts(next)?;
        state.ensure_selection();
        sender = state.events.clone();
        snapshot = state.build_snapshot();
    }

    let _ = sender.send(CoreEvent::SnapshotChanged);
    Ok(snapshot)
}

/// Change only an account's accent colour. The value must come from
/// [`crate::account::ACCOUNT_COLORS`], so snapshots always contain a colour the
/// UI knows how to parse.
pub async fn set_account_color(id: &AccountId, color: &str) -> Result<ModelSnapshot, String> {
    if !is_supported_account_color(color) {
        return Err(format!("unsupported account colour: {color}"));
    }

    let sender;
    let snapshot;
    {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        let mut next = state.config_doc.accounts.clone();
        let account = next
            .iter_mut()
            .find(|account| &account.id == id)
            .ok_or_else(|| format!("unknown account {id}"))?;
        account.color = Some(color.to_string());
        state.replace_accounts(next)?;
        state.ensure_selection();
        sender = state.events.clone();
        snapshot = state.build_snapshot();
    }

    let _ = sender.send(CoreEvent::SnapshotChanged);
    Ok(snapshot)
}

/// Remember a sender address as blocked. This only records the choice in the
/// configuration document; local recipient suggestions exclude it, but no inbox
/// filtering reads it yet. The address is trimmed and lowercased so duplicate
/// blocked senders with different casing collapse.
pub fn block_sender(address: &str) -> Result<(), String> {
    let address = address.trim().to_lowercase();
    if address.is_empty() || !address.contains('@') {
        return Err("this message has no sender address to block".to_string());
    }

    let mut guard = lock_state();
    let state = guard
        .as_mut()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    state.ensure_writable()?;
    if state.config_doc.blocked_senders.contains(&address) {
        return Ok(());
    }
    state.config_doc.blocked_senders.push(address);
    if let Err(error) = config::save(&state.config_path, &state.config_doc) {
        state.config_doc.blocked_senders.pop();
        return Err(format!("save blocked senders: {error}"));
    }
    Ok(())
}

/// Remove an account, its stored password, and every cached row that belongs
/// to it. The credential is deleted before the SQLite row so a failed removal
/// never leaves a secret behind for an account the user can no longer see; if
/// the database delete then fails, the secret is restored.
pub async fn remove_account(id: &AccountId) -> Result<ModelSnapshot, String> {
    let sender;
    let snapshot;
    {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;

        state
            .config_doc
            .accounts
            .iter()
            .find(|account| &account.id == id)
            .ok_or_else(|| format!("unknown account {id}"))?;

        // Revoke the provider session in the background; local cleanup never
        // waits for a remote provider and still proceeds if it fails.
        accounts::revoke_sessions_best_effort(state.config.auth.clone(), vec![id.clone()]);

        // An explicit removal supersedes any unfinished switch. Discard its
        // temporary credential references before deleting the account secret.
        if let Err(error) =
            accounts::discard_switch_intent(&state.store, &state.config.credentials, id)
        {
            log::warn!("discard interrupted switch for removed account {id}: {error}");
        }

        // Cancel live work and advance the generation *before* touching the
        // secret, so a refresh already past its old fence cannot re-persist a
        // rotated credential for an account the user can no longer see.
        if let Err(error) = state.sessions.invalidate(id) {
            log::warn!("invalidate session for removed account {id}: {error}");
        }

        let previous_secret = state.config.credentials.get(id).ok().flatten();
        state
            .config
            .credentials
            .delete(id)
            .map_err(|error| format!("delete password: {error}"))?;
        if let Err(error) = state.config.credentials.delete_session(id) {
            log::warn!("clear session password for {id}: {error}");
        }

        let next: Vec<Account> = state
            .config_doc
            .accounts
            .iter()
            .filter(|account| &account.id != id)
            .cloned()
            .collect();
        if let Err(error) = state.replace_accounts(next) {
            if let Some(secret) = previous_secret
                && let Err(restore) = state.config.credentials.set(id, &secret)
                && let Err(session_restore) = state.config.credentials.set_session(id, &secret)
            {
                log::error!(
                    "restore credential for {id} after account removal failure: {restore}; {session_restore}"
                );
                return Err(format!("{error}; credential restore failed: {restore}"));
            }
            return Err(error);
        }

        // No durable job or pending-auth reference may outlive the account.
        if let Err(error) = state.store.clear_account_jobs(id) {
            log::warn!("clear jobs for removed account {id}: {error}");
        }
        // A refresh already past its fence when the generation was bumped could
        // have re-written a rotated credential; delete once more so nothing
        // stale survives now that future writes are fenced.
        if let Err(error) = state.config.credentials.delete(id) {
            log::warn!("clear credential after invalidating removed account {id}: {error}");
        }
        if let Err(error) = state.config.credentials.delete_session(id) {
            log::warn!("clear session credential after invalidating removed account {id}: {error}");
        }
        // A rollback backup must not outlive the account even if its intent row
        // was already gone.
        accounts::discard_switch_backup(&state.config.credentials, id);

        // Clear any selection that pointed at the removed account, then pick
        // the unified inbox again when other accounts remain.
        let selected_still_exists = match state.selected_folder.as_ref() {
            Some(folder) => state
                .store
                .accounts()
                .map(|accounts| {
                    accounts.into_iter().any(|account| {
                        state.store.folders(&account.id).is_ok_and(|folders| {
                            folders.iter().any(|candidate| &candidate.id == folder)
                        })
                    })
                })
                .unwrap_or(false),
            None => false,
        };
        if !selected_still_exists {
            state.selected_folder = None;
        }
        state.invalidate_open();
        state.selected_conversation = None;
        state.server_more = None;
        state.conversation_limit = INITIAL_PAGE;
        state.ensure_selection();

        sender = state.events.clone();
        snapshot = state.build_snapshot();
    }

    let _ = sender.send(CoreEvent::SnapshotChanged);
    Ok(snapshot)
}

/// Full configuration for one account, for the account editor. The password is
/// intentionally absent because it lives only in the credential store.
pub fn account(id: &AccountId) -> Result<Account, String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    state
        .store
        .accounts()
        .map_err(|error| format!("read accounts: {error}"))?
        .into_iter()
        .find(|account| &account.id == id)
        .ok_or_else(|| format!("unknown account {id}"))
}

/// Open a real IMAP connection with the supplied settings and password without
/// persisting an account. Validation errors and connection failures are both
/// returned as user-facing strings.
pub async fn test_account(input: &AccountInput) -> Result<(), String> {
    input.validate()?;
    let account = input.clone().into_account(AccountId::new(), 0);
    let config = {
        let guard = lock_state();
        guard
            .as_ref()
            .ok_or_else(|| "pige api is not initialized".to_string())?
            .config
            .clone()
    };

    config
        .transport
        .imap_with_password(&account, &input.password)
        .await
        .map_err(|error| format!("Connection test failed: {error}"))?;
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum SecretTarget {
    Persistent,
    /// A brand-new account that never had a persistent secret.
    SessionOnly,
    /// A replacement for an existing account while the OS store is down; an
    /// older persistent secret may still exist and must not be forgotten.
    Transient,
}

pub(super) fn set_secret(
    state: &AppState,
    id: &AccountId,
    secret: &str,
    target: SecretTarget,
) -> Result<(), String> {
    match target {
        SecretTarget::Persistent => state.config.credentials.set(id, secret),
        SecretTarget::SessionOnly => state.config.credentials.set_session(id, secret),
        SecretTarget::Transient => state.config.credentials.set_transient(id, secret),
    }
}

pub(super) fn delete_secret(
    state: &AppState,
    id: &AccountId,
    target: SecretTarget,
) -> Result<(), String> {
    match target {
        SecretTarget::Persistent => state.config.credentials.delete(id),
        SecretTarget::SessionOnly | SecretTarget::Transient => {
            state.config.credentials.delete_session(id)
        }
    }
}

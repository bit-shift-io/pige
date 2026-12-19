//! User settings, configuration backup/restore, and factory reset.

use super::*;

/// The persisted user settings, from the configuration document.
pub fn settings() -> Settings {
    let guard = lock_state();
    match guard.as_ref() {
        Some(state) => state.config_doc.settings.clone(),
        None => Settings::default(),
    }
}

/// Persist user settings into the configuration document, normalising the sync
/// interval first. A failed write leaves the in-memory settings unchanged.
pub fn save_settings(settings: &Settings) -> Result<(), String> {
    let mut guard = lock_state();
    let state = guard
        .as_mut()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    state.ensure_writable()?;
    let mut settings = settings.clone();
    settings.sync_minutes = Settings::clamp_minutes(settings.sync_minutes);
    let previous = state.config_doc.settings.clone();
    state.config_doc.settings = settings;
    if let Err(error) = config::save(&state.config_path, &state.config_doc) {
        state.config_doc.settings = previous;
        return Err(format!("save settings: {error}"));
    }
    Ok(())
}

/// Write the accounts and settings to a dated backup file in the platform's
/// Downloads folder and return its name. Passwords are never included.
pub async fn backup_config() -> Result<String, String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    if !state.config.backups.available() {
        return Err("there is no Downloads folder to save a backup in".to_string());
    }
    let bytes = serde_json::to_vec_pretty(&state.config_doc)
        .map_err(|error| format!("serialise configuration: {error}"))?;
    let name = crate::platform::backup::backup_name(now_ms());
    state
        .config
        .backups
        .write(&name, &bytes)
        .map_err(|error| format!("save backup: {error}"))?;
    Ok(name)
}

/// The backup files in Downloads, newest first.
pub async fn list_backups() -> Result<Vec<String>, String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    state
        .config
        .backups
        .list()
        .map_err(|error| format!("list backups: {error}"))
}

/// Replace accounts and settings with the named backup from Downloads. A bad
/// name or unreadable file leaves the current configuration untouched; on
/// success the previous document is kept as `pige.json.pre-restore`, cache for
/// accounts the backup dropped is cascaded away, and those accounts' stored
/// passwords are deleted.
pub async fn restore_config(file_name: String) -> Result<ConfigOutcome, String> {
    if !crate::platform::backup::is_backup_name(&file_name) {
        return Err(format!("{file_name:?} is not a backup file name"));
    }

    let mut guard = lock_state();
    let state = guard
        .as_mut()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    state.ensure_writable()?;

    let bytes = state
        .config
        .backups
        .read(&file_name)
        .map_err(|error| format!("read backup: {error}"))?;
    let restored: ConfigDocument =
        config::parse_document(&bytes).map_err(|error| format!("read backup: {error}"))?;

    // Everything below is a committed change; a failure before the document is
    // durable leaves the running configuration exactly as it was.
    let previous = state.config_doc.clone();
    if let Err(error) = config::pre_restore_copy(&state.config_path) {
        log::warn!("keep pre-restore copy: {error}");
    }

    // A restore supersedes any interrupted switch, and every current account
    // generation is stale once the document is replaced. Cancel live work
    // *before* rebuilding the mirror so a late worker cannot write into the
    // restored configuration. Bumping generations is deliberately fail-safe:
    // even if the save below fails, in-flight work simply has to restart.
    for account in &previous.accounts {
        if let Err(error) = state.sessions.invalidate(&account.id) {
            log::warn!(
                "invalidate session before restore for {}: {error}",
                account.id
            );
        }
    }

    let dropped: Vec<AccountId> = previous
        .accounts
        .iter()
        .filter(|account| {
            !restored
                .accounts
                .iter()
                .any(|candidate| candidate.id == account.id)
        })
        .map(|account| account.id.clone())
        .collect();

    accounts::revoke_sessions_best_effort(state.config.auth.clone(), dropped.clone());

    state.config_doc = restored;
    if let Err(error) = config::save(&state.config_path, &state.config_doc) {
        state.config_doc = previous;
        return Err(format!("save configuration: {error}"));
    }
    if let Err(error) = state.store.sync_accounts(&state.config_doc.accounts) {
        state.config_doc = previous;
        let _ = config::save(&state.config_path, &state.config_doc);
        return Err(format!("update account cache: {error}"));
    }

    // The restored document is durable. Reconcile any switch that was
    // interrupted before this restore against the restored shapes, so the
    // restored backend is never paired with the other backend's credential.
    // A failure keeps the intent and removes the unmatched active credential;
    // the next start retries the recovery.
    let mut warnings = accounts::reconcile_restored_switches(
        &state.store,
        &state.config.credentials,
        &state.config_doc.accounts,
    );

    // The document is durable; now the dropped accounts' secrets must not
    // linger, or a later restore of the same id would silently re-attach one.
    // A failure is reported rather than hidden: the app cannot both claim a
    // clean restore and keep the old password.
    for id in &dropped {
        // The generation was already advanced before the mirror rebuild. Clean
        // the dropped account's durable jobs and cached provider state now.
        if let Err(error) = state.store.clear_account_jobs(id) {
            log::warn!("clear jobs for restored-away account {id}: {error}");
        }
        if let Err(error) = state.config.credentials.delete(id) {
            log::warn!("delete password for restored-away account {id}: {error}");
            warnings.push(format!(
                "A stored password for a removed account could not be cleared: {error}"
            ));
        }
        if let Err(error) = state.config.credentials.delete_session(id) {
            log::warn!("clear session password for restored-away account {id}: {error}");
        }
        if let Err(error) = accounts::discard_switch_backup_reporting(&state.config.credentials, id)
        {
            log::warn!("discard rollback backup for restored-away account {id}: {error}");
            warnings.push(format!(
                "A rollback credential for a removed account could not be cleared: {error}"
            ));
        }
    }

    state.selected_folder = None;
    state.invalidate_open();
    state.prefetch_generation = state.prefetch_generation.wrapping_add(1);
    state.selected_conversation = None;
    state.server_more = None;
    state.conversation_limit = INITIAL_PAGE;
    state.ensure_selection();

    let sender = state.events.clone();
    let outcome = ConfigOutcome {
        snapshot: state.build_snapshot(),
        settings: state.config_doc.settings.clone(),
        warnings,
    };
    drop(guard);
    let _ = sender.send(CoreEvent::SnapshotChanged);
    Ok(outcome)
}

/// Wipe every account, stored password, cached row, and setting, leaving a
/// working first-run app. Destructive and irreversible.
pub async fn factory_reset() -> Result<ConfigOutcome, String> {
    let mut guard = lock_state();
    let state = guard
        .as_mut()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    state.ensure_writable()?;

    let previous = state.config_doc.clone();
    let ids: Vec<AccountId> = previous
        .accounts
        .iter()
        .map(|account| account.id.clone())
        .collect();

    // Cancel every live generation and discard switch remnants before the
    // destructive write. A worker that started earlier must not repopulate a
    // credential or cache row after the reset. Provider-session revocation is
    // best effort and never delays the local cleanup.
    accounts::revoke_sessions_best_effort(state.config.auth.clone(), ids.clone());
    let mut warnings = accounts::discard_pending_switches(&state.store, &state.config.credentials)?;
    for id in &ids {
        if let Err(error) = state.sessions.invalidate(id) {
            log::warn!("invalidate session during factory reset for {id}: {error}");
        }
    }

    state.config_doc = ConfigDocument::default();
    if let Err(error) = config::save(&state.config_path, &state.config_doc) {
        state.config_doc = previous;
        return Err(format!("save configuration: {error}"));
    }
    if let Err(error) = state.store.sync_accounts(&[]) {
        state.config_doc = previous;
        let _ = config::save(&state.config_path, &state.config_doc);
        return Err(format!("update account cache: {error}"));
    }

    for id in &ids {
        if let Err(error) = state.config.credentials.delete(id) {
            log::warn!("delete password during factory reset for {id}: {error}");
            warnings.push(format!("A stored password could not be cleared: {error}"));
        }
        if let Err(error) = state.config.credentials.delete_session(id) {
            log::warn!("clear session password during factory reset for {id}: {error}");
        }
        // Remove a rollback backup even if its intent row was already lost.
        if let Err(error) = accounts::discard_switch_backup_reporting(&state.config.credentials, id)
        {
            log::warn!("discard rollback backup during factory reset for {id}: {error}");
            warnings.push(format!(
                "A rollback credential could not be cleared during the reset: {error}"
            ));
        }
    }

    // No job, lease, pending-auth reference, or switch intent survives a reset.
    if let Err(error) = state.store.clear_all_jobs() {
        log::warn!("clear durable jobs during factory reset: {error}");
        warnings.push(format!(
            "Some background job state could not be cleared: {error}"
        ));
    }

    // Cached bodies and attachments live as files outside SQLite; clear them so
    // nothing from the previous configuration is left on disk.
    if let Ok(entries) = std::fs::read_dir(&state.config.cache_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let _ = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
        }
    }

    state.selected_folder = None;
    state.invalidate_open();
    state.prefetch_generation = state.prefetch_generation.wrapping_add(1);
    state.selected_conversation = None;
    state.server_more = None;
    state.conversation_limit = INITIAL_PAGE;

    let sender = state.events.clone();
    let outcome = ConfigOutcome {
        snapshot: state.build_snapshot(),
        settings: state.config_doc.settings.clone(),
        warnings,
    };
    drop(guard);
    let _ = sender.send(CoreEvent::SnapshotChanged);
    Ok(outcome)
}

/// Milliseconds since the Unix epoch, or `0` if the clock is before it.
pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

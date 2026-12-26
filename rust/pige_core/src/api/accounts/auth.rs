//! Interactive authentication: starting, answering and finishing a sign-in.

use std::sync::Arc;

use tokio::sync::Mutex as AsyncMutex;

use crate::account::AccountId;
use crate::auth::{
    AuthAnswer, AuthProgress, AuthRequest, AuthenticatedAccount, CredentialSecretRepository,
    SecretPersistence, SecretRepository, StoredCredentials,
};
use crate::providers::AuthAttemptId;

use super::super::mailbox::INTERACTIVE_TIMEOUT;
use super::super::{CoreEvent, ModelSnapshot, lock_state, not_initialized_message};
use super::*;

/// Start an interactive authentication attempt through the configured adapter.
pub async fn begin_auth(request: AuthRequest) -> Result<AuthProgress, String> {
    let service = auth_service()?;
    let mut guard = service.lock().await;
    guard
        .begin(request)
        .await
        .map_err(|error| error.safe_message)
}

/// Start an interactive attempt for a provider that signs in with an account
/// address before any local account exists. Proton's `AuthRequest` has no email
/// field, so new Proton accounts must use this entry point; Google and IMAP
/// intentionally keep their existing `begin` path.
pub async fn begin_auth_with_username(
    provider: crate::providers::ProviderId,
    username: String,
    account: Option<AccountId>,
    enable_contacts: bool,
) -> Result<AuthProgress, String> {
    let service = auth_service()?;
    let mut guard = service.lock().await;
    guard
        .begin_with_username(provider, &username, account, enable_contacts)
        .await
        .map_err(|error| error.safe_message)
}

/// Resume a stored provider session without a password. Proton's cold resume
/// unlocks its key material from the protected mailbox key; a missing or
/// expired session returns the adapter's actionable reauthentication error.
pub async fn resume_auth(account: &AccountId) -> Result<AuthProgress, String> {
    let service = auth_service()?;
    let mut guard = service.lock().await;
    guard
        .resume(account)
        .await
        .map_err(|error| error.safe_message)
}

/// Answer a challenge on an interactive attempt.
pub async fn answer_auth(
    attempt: &AuthAttemptId,
    answer: AuthAnswer,
) -> Result<AuthProgress, String> {
    let service = auth_service()?;
    let mut guard = service.lock().await;
    guard
        .respond(attempt, answer)
        .await
        .map_err(|error| error.safe_message)
}

/// Abandon an interactive attempt. A late answer must be refused by the
/// adapter; this wrapper also releases the service lock.
pub async fn cancel_auth(attempt: &AuthAttemptId) -> Result<(), String> {
    let service = auth_service()?;
    let mut guard = service.lock().await;
    guard
        .cancel(attempt)
        .await
        .map_err(|error| error.safe_message)
}

/// Wait for a desktop-owned interactive result (the loopback redirect). This
/// holds the authentication service only for this one attempt; Android uses
/// [`poll_platform_auth`] so Cancel stays responsive.
pub async fn await_platform_auth(attempt: &AuthAttemptId) -> Result<AuthProgress, String> {
    let service = auth_service()?;
    let mut guard = service.lock().await;
    guard
        .await_platform_completion(attempt)
        .await
        .map_err(|error| error.safe_message)
}

/// Consume a validated Android/JNI result if one is waiting. `Ok(None)` means
/// the consent UI has not answered yet; it is not an account and never an
/// implicit success.
pub async fn poll_platform_auth(attempt: &AuthAttemptId) -> Result<Option<AuthProgress>, String> {
    let service = auth_service()?;
    let mut guard = service.lock().await;
    guard
        .deliver_platform_result(attempt)
        .await
        .map_err(|error| error.safe_message)
}

/// Commit a completed native provider authentication, optionally attaching the
/// R6 contact sources the user opted into.
///
/// Google contacts are a separate authorization, so its sources are registered
/// only when the completed credential actually granted both People read
/// scopes. Proton contacts are part of the account session and are read-only;
/// the user's opt-in is enough to attach `proton.contacts`. The account/switch
/// commit remains the same generation-fenced F10 path.
pub async fn finish_auth_with_contacts(
    mut authenticated: AuthenticatedAccount,
    enable_contacts: bool,
) -> Result<(AccountId, ModelSnapshot), String> {
    let provider = authenticated.account.provider_id();
    let sources = match provider.as_str() {
        crate::providers::GMAIL_PROVIDER => {
            // The contacts capability follows the scopes Google actually
            // granted, not the scopes this attempt requested. A user can
            // decline the People consent while keeping mail, and that mail-only
            // grant must not register sources.
            if enable_contacts && google_contacts_granted(&authenticated)? {
                Some(crate::account::google_contact_sources())
            } else {
                None
            }
        }
        crate::providers::PROTON_PROVIDER => {
            enable_contacts.then(crate::account::proton_contact_sources)
        }
        _ if enable_contacts => {
            return Err(
                "contacts can only be enabled for a native Google or Proton account".to_string(),
            );
        }
        _ => None,
    };
    if let Some(sources) = &sources {
        for source in sources {
            match authenticated
                .account
                .contact_sources
                .iter_mut()
                .find(|existing| existing.id == source.id)
            {
                Some(existing) => existing.enabled = true,
                None => authenticated.account.contact_sources.push(source.clone()),
            }
        }
    }
    let (id, snapshot) = finish_auth(authenticated).await?;
    if let Some(sources) = sources {
        // R6 owns the durable source state. Register the same ids the account
        // configuration now lists so the next maintenance pass can run them.
        let guard = lock_state();
        let state = guard
            .as_ref()
            .ok_or_else(|| not_initialized_message().to_string())?;
        for source in sources {
            state
                .store
                .upsert_contact_source_with_kind(&id, &source.id, None, &source.kind)
                .map_err(|error| format!("register contact source: {error}"))?;
            state
                .store
                .set_contact_source_enabled(&id, &source.id, true)
                .map_err(|error| format!("enable contact source: {error}"))?;
        }
    }
    Ok((id, snapshot))
}

/// Whether the completed Google attempt actually granted both People read
/// scopes. The staged secret records the provider's granted-scope list, so a
/// mail-only consent can never turn contacts on through the requested scopes.
pub(crate) fn google_contacts_granted(
    authenticated: &AuthenticatedAccount,
) -> Result<bool, String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| not_initialized_message().to_string())?;
    let secrets = CredentialSecretRepository::new(state.config.credentials.clone());
    let scopes = match secrets
        .load_staged(&authenticated.credential_ref)
        .map_err(|error| error.safe_message)?
        .map(|envelope| envelope.credentials)
    {
        Some(StoredCredentials::Google(session)) => session.scopes,
        _ => Vec::new(),
    };
    Ok(contacts_scopes_granted(&scopes))
}

#[cfg(feature = "provider-google")]
pub(crate) fn contacts_scopes_granted(scopes: &[String]) -> bool {
    use crate::providers::google::{CONTACTS_OTHER_READONLY_SCOPE, CONTACTS_READONLY_SCOPE};
    [CONTACTS_READONLY_SCOPE, CONTACTS_OTHER_READONLY_SCOPE]
        .iter()
        .all(|required| scopes.iter().any(|granted| granted == required))
}

#[cfg(not(feature = "provider-google"))]
pub(crate) fn contacts_scopes_granted(_scopes: &[String]) -> bool {
    false
}

/// Ask the authentication adapter to revoke accounts' provider sessions. This
/// is deliberately best-effort and runs in the background: local removal must
/// still happen, and a provider that cannot be reached must not block it.
pub(crate) fn revoke_sessions_best_effort(
    service: Option<Arc<AsyncMutex<Box<dyn crate::auth::AuthenticationService>>>>,
    accounts: Vec<AccountId>,
) {
    if accounts.is_empty() {
        return;
    }
    let Some(service) = service else {
        return;
    };
    tokio::spawn(async move {
        let mut guard = service.lock().await;
        for account in accounts {
            if let Err(error) = guard.revoke(&account).await {
                log::warn!(
                    "revoke provider session for {account}: {}",
                    error.safe_message
                );
            }
        }
    });
}

pub(crate) fn auth_service()
-> Result<Arc<AsyncMutex<Box<dyn crate::auth::AuthenticationService>>>, String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| not_initialized_message().to_string())?;
    state
        .config
        .auth
        .clone()
        .ok_or_else(|| "interactive authentication is not available for this provider".to_string())
}

/// Commit a newly authenticated account. An already-known id is an existing
/// account re-authentication, so it takes the guarded switch path instead of
/// creating a duplicate.
pub async fn finish_auth(
    authenticated: AuthenticatedAccount,
) -> Result<(AccountId, ModelSnapshot), String> {
    let id = authenticated.account.id.clone();
    let exists = {
        let guard = lock_state();
        guard.as_ref().is_some_and(|state| {
            state
                .config_doc
                .accounts
                .iter()
                .any(|account| account.id == id)
        })
    };
    if exists {
        let snapshot = switch_backend(&id, authenticated).await?;
        return Ok((id, snapshot));
    }

    let sender;
    let snapshot;
    {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| not_initialized_message().to_string())?;
        state.ensure_writable()?;

        let mut account = authenticated.account.clone();
        // A brand-new account must be backed by a live pending attempt. Account
        // removal/reset delete pending rows even when the background provider
        // revocation has not run yet, so a late completed login can never
        // resurrect a removed account or save a staged credential.
        let pending = state
            .store
            .pending_auth_for_account(&account.id)
            .map_err(map_store)?;
        let Some(pending) = pending else {
            let secrets = CredentialSecretRepository::with_gate(
                state.config.credentials.clone(),
                state.store.clone(),
            );
            let _ = secrets.discard_staged(&authenticated.credential_ref);
            return Err("the authentication attempt is no longer active; start again".to_string());
        };
        if pending.account.as_ref() != Some(&account.id) {
            let secrets = CredentialSecretRepository::with_gate(
                state.config.credentials.clone(),
                state.store.clone(),
            );
            let _ = secrets.discard_staged(&authenticated.credential_ref);
            return Err(
                "the authentication attempt does not match this account; start again".to_string(),
            );
        }
        if !state.config.providers.supports(&account.provider_id()) {
            return Err(format!(
                "the `{}` provider is not available in this build",
                account.provider_id()
            ));
        }
        let sort_order = state
            .config_doc
            .accounts
            .iter()
            .map(|account| account.sort_order)
            .max()
            .map_or(0, |maximum| maximum.saturating_add(1));
        account.sort_order = sort_order;
        account.color = account
            .color
            .clone()
            .or_else(|| Some(crate::account::default_account_color(sort_order).to_string()));
        if account.label.trim().is_empty() {
            account.label = if account.email.trim().is_empty() {
                "Account".to_string()
            } else {
                account.email.clone()
            };
        }

        let secrets = CredentialSecretRepository::with_gate(
            state.config.credentials.clone(),
            state.store.clone(),
        );
        let staged = secrets
            .load_staged(&authenticated.credential_ref)
            .map_err(map_secret)?
            .ok_or_else(|| {
                "the authentication candidate is no longer available; start again".to_string()
            })?;
        let ctx = state
            .sessions
            .context(&account.id, INTERACTIVE_TIMEOUT)
            .map_err(|error| error.safe_message)?;
        let write = match authenticated.persistence {
            SecretPersistence::Persistent => secrets.save(&ctx, &staged),
            SecretPersistence::SessionOnly => secrets.save_session(&ctx, &staged),
        };
        if let Err(error) = write {
            let _ = secrets.discard_staged(&authenticated.credential_ref);
            return Err(map_secret(error));
        }

        let mut next = state.config_doc.accounts.clone();
        next.push(account.clone());
        if let Err(error) = state.replace_accounts(next) {
            let _ = secrets.delete(&account.id);
            let _ = secrets.discard_staged(&authenticated.credential_ref);
            return Err(error);
        }
        let _ = secrets.discard_staged(&authenticated.credential_ref);

        state.ensure_selection();
        sender = state.events.clone();
        snapshot = state.build_snapshot();
    }

    let _ = sender.send(CoreEvent::SnapshotChanged);
    Ok((id, snapshot))
}

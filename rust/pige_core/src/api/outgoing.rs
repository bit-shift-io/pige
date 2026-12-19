//! Delivery preview, sending, the outbox, and drafts.

use super::*;

/// A failed recipient-delivery preview.
///
/// A network/key lookup failure must not be presented as a recipient policy
/// refusal: offline and transient failures leave delivery "unknown" and let
/// submit re-check and fail closed. Only provider policy refusals
/// (`Forbidden`/`Unsupported`) keep Send disabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryPreviewError {
    pub message: String,
    /// Whether this is a recipient-policy refusal that must block sending.
    pub blocks_send: bool,
}

impl DeliveryPreviewError {
    pub fn policy(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            blocks_send: true,
        }
    }

    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            blocks_send: false,
        }
    }
}

impl fmt::Display for DeliveryPreviewError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// Resolve each recipient's delivery classification before sending.
///
/// This is a network read through the account's submission service: Proton
/// resolves its key/contact policy and blocks on any policy it cannot honor.
/// Providers without a recipient-level policy return an empty preview, which
/// the compose screen treats as "nothing to add" rather than an encryption
/// claim. The message is not queued and no draft is created.
pub async fn preview_delivery(
    message: &OutgoingMessage,
) -> Result<DeliveryPreview, DeliveryPreviewError> {
    let (config, sessions, account) = {
        let guard = lock_state();
        let state = guard
            .as_ref()
            .ok_or_else(|| DeliveryPreviewError::transient(not_initialized_message()))?;
        let account = find_account(&state.store, &message.account_id)
            .map_err(DeliveryPreviewError::transient)?;
        (state.config.clone(), state.sessions.clone(), account)
    };
    // Only Proton has a recipient-level security policy. Do not open an
    // IMAP/Gmail connection just to render "nothing to add" in compose.
    if account.provider_id().as_str() != crate::providers::PROTON_PROVIDER {
        return Ok(DeliveryPreview::default());
    }
    let ctx = sessions
        .context(&account.id, INTERACTIVE_TIMEOUT)
        .map_err(|error| DeliveryPreviewError::transient(error.safe_message))?;
    let mut session = ctx
        .bound(config.providers.open(&account, &ctx))
        .await
        .map_err(|error| DeliveryPreviewError::transient(error.safe_message))?;
    let service = session
        .submission_service()
        .map_err(|error| DeliveryPreviewError::transient(mailbox::provider_message(error)))?;
    let recipients = service.classify(message, &ctx).await.map_err(|error| {
        if matches!(
            error.kind,
            crate::providers::ErrorKind::Forbidden | crate::providers::ErrorKind::Unsupported
        ) {
            DeliveryPreviewError::policy(error.safe_message)
        } else {
            DeliveryPreviewError::transient(error.safe_message)
        }
    })?;
    Ok(DeliveryPreview { recipients })
}

/// Queue a message durably, then try to flush this account's outbox. A network
/// failure leaves the row queued and reports `queued: true`; a hard send
/// failure (for example a rejected recipient) keeps the compose form open by
/// returning the outbox error.
pub async fn send_mail(message: OutgoingMessage) -> Result<SendOutcome, String> {
    let (config, sessions, scheduler, account, id, sender) = {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        let account = find_account(&state.store, &message.account_id)?;
        // The compose UI has no attachment picker yet, so it passes no parts.
        // The submission layer still persists the empty vector and the stable
        // operation id before any network work.
        let id = send::queue_submission(&state.store, message, Vec::new())
            .map_err(|error| format!("queue message: {error}"))?;
        (
            state.config.clone(),
            state.sessions.clone(),
            state.scheduler.clone(),
            account,
            id,
            state.events.clone(),
        )
    };
    let _ = sender.send(CoreEvent::SnapshotChanged);

    let store = Arc::new(
        Store::open(database_path(&config.data_dir))
            .map_err(|error| format!("open outbox store: {error}"))?,
    );
    flush_outbox_now(store.clone(), &config, &sessions, &scheduler, &account).await;

    let entry = store
        .outbox_entry(&id)
        .map_err(|error| format!("read outbox: {error}"))?;
    let queued = entry.as_ref().is_some_and(|entry| {
        matches!(
            entry.state,
            send::SubmissionState::Queued
                | send::SubmissionState::Preparing
                | send::SubmissionState::Submitting
        )
    });
    let failure = entry.as_ref().and_then(|entry| match entry.state {
        send::SubmissionState::Rejected | send::SubmissionState::Uncertain => {
            entry.error.clone().or_else(|| {
                Some(
                    "the message may already have been sent; check Sent before retrying"
                        .to_string(),
                )
            })
        }
        _ => None,
    });

    let snapshot = snapshot();
    let _ = sender.send(CoreEvent::SnapshotChanged);
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(SendOutcome { snapshot, queued })
}

/// Send an existing draft. The row keeps its id and its provider draft
/// identity, leaves the Drafts list, and goes through the durable submission
/// state machine; after delivery the finalize pass removes the server draft
/// copy. An offline send leaves the row queued like any other send.
pub async fn send_draft(id: &OutboxId, message: OutgoingMessage) -> Result<SendOutcome, String> {
    let (config, sessions, scheduler, account, sender) = {
        let guard = lock_state();
        let state = guard
            .as_ref()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        let account = find_account(&state.store, &message.account_id)?;
        let entry = state
            .store
            .outbox_entry(id)
            .map_err(|error| format!("read draft: {error}"))?
            .ok_or_else(|| "this draft no longer exists".to_string())?;
        if entry.state != send::SubmissionState::Draft {
            return Err("this draft is no longer editable".to_string());
        }
        if message.recipients().is_empty() {
            return Err("message has no recipients".to_string());
        }
        // Update the fields first (keeping the row's id), then hand the row to
        // the submission state machine. The stored draft bytes are dropped so
        // the send builds fresh envelope bytes: the Bcc header stays out of
        // the delivered message.
        send::update_draft(&state.store, id, &message)
            .map_err(|error| format!("update draft: {error}"))?;
        state
            .store
            .clear_outbox_raw(id)
            .map_err(|error| format!("update draft: {error}"))?;
        if !state
            .store
            .queue_outbox_draft(id)
            .map_err(|error| format!("queue message: {error}"))?
        {
            return Err("this draft is no longer editable".to_string());
        }
        (
            state.config.clone(),
            state.sessions.clone(),
            state.scheduler.clone(),
            account,
            state.events.clone(),
        )
    };
    let _ = sender.send(CoreEvent::SnapshotChanged);

    let store = Arc::new(
        Store::open(database_path(&config.data_dir))
            .map_err(|error| format!("open outbox store: {error}"))?,
    );
    flush_outbox_now(store.clone(), &config, &sessions, &scheduler, &account).await;

    let entry = store
        .outbox_entry(id)
        .map_err(|error| format!("read outbox: {error}"))?;
    let queued = entry.as_ref().is_some_and(|entry| {
        matches!(
            entry.state,
            send::SubmissionState::Queued
                | send::SubmissionState::Preparing
                | send::SubmissionState::Submitting
        )
    });
    let failure = entry.as_ref().and_then(|entry| match entry.state {
        send::SubmissionState::Rejected | send::SubmissionState::Uncertain => {
            entry.error.clone().or_else(|| {
                Some(
                    "the message may already have been sent; check Sent before retrying"
                        .to_string(),
                )
            })
        }
        _ => None,
    });

    let snapshot = snapshot();
    let _ = sender.send(CoreEvent::SnapshotChanged);
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(SendOutcome { snapshot, queued })
}

/// Try to flush an account's outbox now: provider submission when reachable,
/// otherwise the SMTP-only fallback. Every row stays durable on any failure;
/// accepted rows only retry the Sent copy (and the draft-copy cleanup) later.
pub(super) async fn flush_outbox_now(
    store: Arc<Store>,
    config: &Config,
    sessions: &Arc<crate::auth::AccountSessionManager>,
    scheduler: &AccountScheduler,
    account: &Account,
) {
    // Submission is a provider capability from F9 onwards. The flush runs
    // under the same per-account gate as sync and mutations, so a sync pass can
    // never read and reconcile the `submitting` row while SMTP delivery is in
    // flight.
    let Ok(ctx) = sessions.context(&account.id, INTERACTIVE_TIMEOUT) else {
        return;
    };
    let providers = config.providers.clone();
    let transports = config.transport.clone();
    let target = account.clone();
    let inner_ctx = ctx.clone();
    let delivery = async move {
        let ctx = &inner_ctx;
        match ctx.bound(providers.open(&target, ctx)).await {
            Ok(mut session) => match session.submission_service() {
                Ok(service) => {
                    if let Err(error) = bounded_flush(&store, &target, service.as_mut(), ctx).await
                    {
                        log::warn!("flush outbox for {}: {error}", target.label);
                    }
                }
                Err(error) => {
                    log::warn!(
                        "no submission service for {}: {}",
                        target.label,
                        error.safe_message
                    );
                }
            },
            Err(error) => {
                log::debug!(
                    "outbox provider for {} is unreachable: {}",
                    target.label,
                    error.safe_message
                );
                // IMAP is only needed for the Sent copy and mailbox reads;
                // SMTP can still deliver. Keep the durable state machine
                // but build the submission service directly from the
                // protocol transports, so the message is not stranded just
                // because the mailbox connection failed.
                if ctx.ensure_active().is_ok() && target.imap_smtp().is_some() {
                    let mut fallback = ImapSubmission::new(transports, target.clone());
                    if let Err(error) = bounded_flush(&store, &target, &mut fallback, ctx).await {
                        log::warn!("SMTP-only flush outbox for {}: {error}", target.label);
                    }
                }
            }
        }
    };
    if let Err(error) = scheduler.run_interactive(&ctx, delivery).await {
        log::debug!(
            "outbox for {} is waiting for the account gate: {error}",
            account.label
        );
    }
}

/// Save a new draft. The row is durable before anything touches the network;
/// while online the provider copy is pushed in the background, and offline the
/// row waits for the next sync.
pub fn save_draft(message: OutgoingMessage) -> Result<OutboxId, String> {
    let sender;
    let id;
    let kick;
    {
        let guard = lock_state();
        let state = guard
            .as_ref()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        let account = find_account(&state.store, &message.account_id)?;
        id = send::save_draft(&state.store, message)
            .map_err(|error| format!("save draft: {error}"))?;
        kick = (
            state.config.clone(),
            state.sessions.clone(),
            state.scheduler.clone(),
            account,
        );
        sender = state.events.clone();
    }
    let _ = sender.send(CoreEvent::SnapshotChanged);
    let (config, sessions, scheduler, account) = kick;
    spawn_draft_push(config, sessions, scheduler, account);
    Ok(id)
}

/// Replace an existing draft's fields while keeping its id (and its provider
/// Message-ID). While online the replacement is pushed in the background.
pub fn update_draft(id: &OutboxId, message: OutgoingMessage) -> Result<(), String> {
    let sender;
    let kick;
    {
        let guard = lock_state();
        let state = guard
            .as_ref()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        let account = find_account(&state.store, &message.account_id)?;
        send::update_draft(&state.store, id, &message)
            .map_err(|error| format!("update draft: {error}"))?;
        kick = (
            state.config.clone(),
            state.sessions.clone(),
            state.scheduler.clone(),
            account,
        );
        sender = state.events.clone();
    }
    let _ = sender.send(CoreEvent::SnapshotChanged);
    let (config, sessions, scheduler, account) = kick;
    spawn_draft_push(config, sessions, scheduler, account);
    Ok(())
}

/// Push every pending draft for `account` in the background.
///
/// Deliberately best-effort and once-only: without a runtime, with the account
/// gate busy, or with the provider unreachable, the row keeps its pending push
/// state and the next sync pass pushes it instead. Failures never loop.
pub(super) fn spawn_draft_push(
    config: Config,
    sessions: Arc<crate::auth::AccountSessionManager>,
    scheduler: Arc<AccountScheduler>,
    account: Account,
) {
    tokio::spawn(async move {
        push_drafts_best_effort(config, sessions, scheduler, account).await;
    });
}

pub(super) async fn push_drafts_best_effort(
    config: Config,
    sessions: Arc<crate::auth::AccountSessionManager>,
    scheduler: Arc<AccountScheduler>,
    account: Account,
) {
    let Ok(store) = Store::open(database_path(&config.data_dir)) else {
        return;
    };
    // Only wake the network when a draft actually owes a push.
    let pending = match store.outbox_drafts(Some(&account.id)) {
        Ok(pending) => pending,
        Err(error) => {
            log::warn!("read pending drafts for {}: {error}", account.label);
            return;
        }
    };
    if !pending.iter().any(|entry| entry.draft.needs_push()) {
        return;
    }
    let Ok(ctx) = sessions.context(&account.id, INTERACTIVE_TIMEOUT) else {
        return;
    };
    let providers = config.providers.clone();
    let push = async {
        match ctx.bound(providers.open(&account, &ctx)).await {
            Ok(mut session) => {
                let Some(drafts) = session.drafts.as_mut() else {
                    return;
                };
                if let Err(error) =
                    send::draft_sync::flush_draft_pushes(&store, &account, drafts.as_mut(), &ctx)
                        .await
                {
                    log::warn!("draft push for {}: {error}", account.label);
                }
            }
            Err(error) => log::debug!(
                "draft push for {} is offline: {}",
                account.label,
                error.safe_message
            ),
        }
    };
    if let Err(error) = scheduler.run_interactive(&ctx, push).await {
        log::debug!(
            "draft push for {} waited out the account gate: {error}",
            account.label
        );
    }
}

/// Drain a discard's pending server deletes in the background, after a local
/// discard. Best-effort and once-only, like [`spawn_draft_push`]: the
/// tombstones the drain cannot confirm stay queued for the next sync pass.
pub(super) fn spawn_draft_delete(
    config: Config,
    sessions: Arc<crate::auth::AccountSessionManager>,
    scheduler: Arc<AccountScheduler>,
    account: Account,
) {
    tokio::spawn(async move {
        let Ok(ctx) = sessions.context(&account.id, INTERACTIVE_TIMEOUT) else {
            return;
        };
        let providers = config.providers.clone();
        let drain = async {
            match ctx.bound(providers.open(&account, &ctx)).await {
                Ok(mut session) => {
                    let store = match Store::open(database_path(&config.data_dir)) {
                        Ok(store) => store,
                        Err(error) => {
                            log::debug!("draft delete for {}: {error}", account.label);
                            return;
                        }
                    };
                    if let Ok(drafts) = session.drafts_service()
                        && let Ok(removed) = send::draft_sync::flush_draft_deletes(
                            &store,
                            &account,
                            drafts.as_mut(),
                            &ctx,
                        )
                        .await
                        && removed > 0
                    {
                        log::debug!("deleted {removed} discarded draft(s) for {}", account.label);
                    }
                }
                Err(error) => log::debug!(
                    "draft delete for {} is offline: {}",
                    account.label,
                    error.safe_message
                ),
            }
        };
        if let Err(error) = scheduler.run_interactive(&ctx, drain).await {
            log::debug!(
                "draft delete for {} waited out the account gate: {error}",
                account.label
            );
        }
    });
}

/// Delete a draft and its provider copy, then refresh the snapshot.
///
/// The local row is removed immediately; the server copy is deleted in the
/// background. The deleted identity is recorded first, so if that delete
/// cannot run (offline, gate busy) the tombstone both keeps the pull from
/// re-importing the still-existing copy and queues the delete for the next
/// sync pass.
pub fn discard_draft(id: &OutboxId) -> Result<ModelSnapshot, String> {
    let sender;
    let snapshot;
    let delete;
    {
        let guard = lock_state();
        let state = guard
            .as_ref()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        let entry = state
            .store
            .outbox_entry(id)
            .map_err(|error| format!("read draft: {error}"))?;
        delete = entry.and_then(|entry| {
            let (remote_id, folder) = entry.draft.identity()?;
            let account = find_account(&state.store, &entry.message.account_id).ok()?;
            // The tombstone is recorded before the row is deleted: a crash in
            // between leaves a harmless extra tombstone, never a resurrection.
            state
                .store
                .insert_draft_tombstone(&entry.message.account_id, remote_id, folder)
                .map_err(|error| format!("record discard: {error}"))
                .ok()?;
            Some((
                state.config.clone(),
                state.sessions.clone(),
                state.scheduler.clone(),
                account,
            ))
        });
        send::discard_draft(&state.store, id).map_err(|error| format!("discard draft: {error}"))?;
        sender = state.events.clone();
        snapshot = state.build_snapshot();
    }
    if let Some((config, sessions, scheduler, account)) = delete {
        spawn_draft_delete(config, sessions, scheduler, account);
    }
    let _ = sender.send(CoreEvent::SnapshotChanged);
    Ok(snapshot)
}

/// Drafts for the Drafts folder, newest first across every account.
pub fn list_drafts() -> Result<Vec<OutboxEntry>, String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    state
        .store
        .outbox_drafts(None)
        .map_err(|error| format!("list drafts: {error}"))
}

/// Drafts for one account, used by an account-scoped Drafts folder.
pub fn list_drafts_for(account: &AccountId) -> Result<Vec<OutboxEntry>, String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    state
        .store
        .outbox_drafts(Some(account))
        .map_err(|error| format!("list drafts: {error}"))
}

/// Load one full draft, including its body, for editing.
pub fn draft(id: &OutboxId) -> Result<Option<OutboxEntry>, String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    state
        .store
        .outbox_entry(id)
        .map_err(|error| format!("read draft: {error}"))
}

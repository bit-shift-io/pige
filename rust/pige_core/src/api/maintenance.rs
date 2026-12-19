//! Bounded background maintenance passes (Android WorkManager): mail sync, body warm-up, history and contact learning, and their cancellation.

use super::*;

/// The cancellation token of the currently running native maintenance slice.
/// WorkManager's `onStopped` cancels this through [`cancel_maintenance`].
///
/// `stop_pending` closes the race where a worker is stopped before its pass has
/// installed a token: the next pass consumes the flag and exits immediately
/// instead of running a full budget that the OS already cancelled.
#[derive(Default)]
pub(super) struct MaintenanceGate {
    pub(crate) token: Option<Arc<CancellationToken>>,
    pub(crate) stop_pending: bool,
}

pub(super) static MAINTENANCE_CANCEL: Mutex<MaintenanceGate> = Mutex::new(MaintenanceGate {
    token: None,
    stop_pending: false,
});

/// Stop the current [`run_maintenance`] slice.
///
/// Cancellation is observed during the mail/outbox phase as well as between
/// contact/history pages, so the last committed page and its checkpoint
/// survive. This is the bridge used by Android when WorkManager stops the
/// worker; it is safe to call with no maintenance running.
pub fn cancel_maintenance() {
    let mut guard = MAINTENANCE_CANCEL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match guard.token.as_ref() {
        Some(token) => token.cancel(),
        // No pass is running yet. Remember the stop so the pass that WorkManager
        // is about to start does not do a full budget of work first.
        None => guard.stop_pending = true,
    }
}

/// Cancellation and wall-clock scope for one maintenance pass.
///
/// The default (no deadline, no token) is an ordinary interactive sync: every
/// account keeps its own [`SYNC_TIMEOUT`]. A maintenance pass supplies both so
/// one slow account cannot outlive the worker's budget and a stop during the
/// mail phase is observed by the provider call itself, not after it returns.
#[derive(Clone, Default)]
pub(super) struct SyncBounds {
    deadline: Option<tokio::time::Instant>,
    cancel: Option<Arc<CancellationToken>>,
}

impl SyncBounds {
    pub(crate) fn new(deadline: tokio::time::Instant, cancel: Arc<CancellationToken>) -> Self {
        Self {
            deadline: Some(deadline),
            cancel: Some(cancel),
        }
    }

    /// Whether the pass has been stopped or has reached its overall deadline.
    pub(crate) fn stopped(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
            || self
                .deadline
                .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
    }

    /// Bounded passes run mail/outbox only; history gets its own reserved slice
    /// after the mail phase instead of being learned twice.
    pub(crate) fn is_bounded(&self) -> bool {
        self.deadline.is_some() || self.cancel.is_some()
    }

    /// The timeout for one account operation, capped by the pass deadline.
    pub(crate) fn remaining(&self, cap: std::time::Duration) -> std::time::Duration {
        match self.deadline {
            Some(deadline) => deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(cap),
            None => cap,
        }
    }

    /// Combine the maintenance stop with the account's generation cancellation.
    /// The returned guard cancels the listener task on drop, including early
    /// returns, so a background context never outlives its pass.
    pub(crate) fn context_with_cancel(
        &self,
        ctx: OperationContext,
    ) -> (OperationContext, Option<CancelListener>) {
        match &self.cancel {
            Some(cancel) => {
                let (ctx, listener) = with_maintenance_cancel(ctx, cancel);
                (ctx, Some(CancelListener(listener)))
            }
            None => (ctx, None),
        }
    }
}

/// Cancels a combined account/maintenance listener token when its account
/// operation finishes, so the spawned listener neither lingers nor leaks.
pub(super) struct CancelListener(CancellationToken);

impl Drop for CancelListener {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Run one bounded native maintenance pass without an activity.
///
/// Mail and outbox delivery run first, so interactive work and already-queued
/// mail keep priority. Any remaining budget is shared between one header-history
/// slice and one contact-source snapshot slice per account. Nothing here
/// promises continuous background sync: WorkManager's periodic minimum is 15
/// minutes and a stopped worker leaves durable checkpoints for the next pass.
pub async fn run_maintenance(budget: std::time::Duration) -> Result<(), String> {
    run_maintenance_with(budget, budget).await
}

/// [`run_maintenance`] with mail sync capped by `mail_budget` and the rest of
/// the pass (prefetch, history, contacts) by `budget`, counted from the end of
/// the mail phase. Android's worker gives mail far longer than the learning
/// work: a pass cut off mid-account loses nothing, but finishing the Inbox is
/// what the user notices.
pub async fn run_maintenance_with(
    mail_budget: std::time::Duration,
    budget: std::time::Duration,
) -> Result<(), String> {
    if !is_initialized() {
        return Err("pige api is not initialized".to_string());
    }
    let token = Arc::new(CancellationToken::new());
    {
        let mut gate = MAINTENANCE_CANCEL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(previous) = gate.token.replace(token.clone()) {
            // A newer maintenance pass supersedes an older one; the older
            // slice exits with its last committed checkpoint.
            previous.cancel();
        }
        if std::mem::take(&mut gate.stop_pending) {
            // WorkManager stopped the worker before this pass installed its
            // token. Honour that stop instead of running a full budget.
            token.cancel();
        }
    }
    let deadline = tokio::time::Instant::now() + budget;
    let bounds = SyncBounds::new(deadline, token.clone());
    let result = run_maintenance_inner(&bounds, mail_budget, token.clone()).await;
    // Release the listener tasks and make a late cancel a no-op.
    token.cancel();
    {
        let mut gate = MAINTENANCE_CANCEL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if gate
            .token
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &token))
        {
            gate.token = None;
        }
    }
    result
}

pub(super) async fn run_maintenance_inner(
    bounds: &SyncBounds,
    mail_budget: std::time::Duration,
    cancel: Arc<CancellationToken>,
) -> Result<(), String> {
    // Interactive mail and outbox delivery keep priority over local learning.
    // The pass deadline and stop token reach every account context, and the
    // outer timeout is a hard backstop if an adapter ignores its context.
    // Mail gets its own, longer budget: logging in to every account and
    // paging the Inbox on a phone connection does not fit in the short
    // learning budget, and a pass cut off mid-account used to lose its new
    // mail notifications. The pages stop at the mail deadline themselves; the
    // outer timeout is only a backstop, with grace so that clean stop (which
    // still notifies) wins the race.
    let mail_started = tokio::time::Instant::now();
    if !cancel.is_cancelled() {
        let mail_bounds = SyncBounds::new(mail_started + mail_budget, cancel.clone());
        match tokio::time::timeout(
            mail_budget + MAINTENANCE_GRACE,
            sync_all_with_bounds(&mail_bounds),
        )
        .await
        {
            Ok(Err(error)) => log::warn!("maintenance mail sync: {error}"),
            Ok(Ok(_)) => log::info!(
                "maintenance mail sync finished in {:.1}s",
                mail_started.elapsed().as_secs_f32()
            ),
            Err(_) => log::warn!(
                "maintenance mail sync hit its {}s backstop",
                (mail_budget + MAINTENANCE_GRACE).as_secs()
            ),
        }
    }
    if cancel.is_cancelled() {
        log::info!("maintenance stopped by WorkManager after the mail phase");
        return Ok(());
    }
    // Prefetch, history and contacts share the caller's budget, counted from
    // the end of the mail phase.
    let deadline = tokio::time::Instant::now()
        + bounds
            .deadline
            .map(|end| end.saturating_duration_since(mail_started))
            .unwrap_or_default();

    // Warm the newest Inbox bodies so mail opened after a notification or a
    // cold start reads without a download. Up to half the remaining budget;
    // each body is cached as it lands, so a cut-off pass keeps its progress.
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if !remaining.is_zero() {
        tokio::select! {
            _ = tokio::time::timeout(remaining / 2, prefetch_bodies()) => {}
            _ = cancel.cancelled() => return Ok(()),
        }
    }

    let (config, store, sessions, scheduler, accounts, sender) = {
        let guard = lock_state();
        let state = guard
            .as_ref()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        (
            state.config.clone(),
            state.store.clone(),
            state.sessions.clone(),
            state.scheduler.clone(),
            state
                .store
                .accounts()
                .map_err(|error| format!("read accounts: {error}"))?,
            state.events.clone(),
        )
    };

    // Resolve the enabled contact sources first. If any exist, reserve half of
    // the remaining pass for them: history resumes from a durable cursor, so a
    // starving history crawl must not consume the only budget contacts get.
    let contact_targets: Vec<(&Account, &crate::providers::ContactSourceId, &str)> = accounts
        .iter()
        .flat_map(|account| {
            account
                .contact_sources
                .iter()
                .filter(|configured| configured.enabled)
                .filter(|configured| {
                    store
                        .contact_source_state(&account.id, &configured.id)
                        .is_ok_and(|state| state.enabled)
                })
                .map(move |configured| (account, &configured.id, configured.kind.as_str()))
        })
        .collect();

    let now = tokio::time::Instant::now();
    let mut history_deadline = deadline;
    if !contact_targets.is_empty() && now < deadline {
        history_deadline = now + (deadline - now) / 2;
    }

    // One bounded history slice per account, then one contact slice per enabled
    // source. Both resume from their durable cursors on the next pass. History
    // may use its reserved share only; unused time falls through to contacts.
    for account in &accounts {
        if cancel.is_cancelled() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= history_deadline {
            break;
        }
        let remaining = history_deadline.saturating_duration_since(tokio::time::Instant::now());
        let Ok(ctx) = sessions.context(&account.id, remaining) else {
            continue;
        };
        let (ctx, _listener) = bounds.context_with_cancel(ctx);
        let budget = WorkBudget::new(
            crate::sync::history::HISTORY_PAGE_SIZE,
            crate::sync::history::HISTORY_MAX_PAGES,
            history_deadline,
        );
        match crate::sync::history::learn_account_slice(
            &store,
            &config.providers,
            account,
            &ctx,
            budget,
            &scheduler,
        )
        .await
        {
            Ok(progress) => log::debug!(
                "maintenance history for {}: scanned {} complete {}",
                account.label,
                progress.scanned,
                progress.complete
            ),
            Err(error) => log::debug!(
                "maintenance history for {}: {}",
                account.label,
                error.safe_message
            ),
        }
    }

    for (account, source, kind) in contact_targets {
        if cancel.is_cancelled() || tokio::time::Instant::now() >= deadline {
            return Ok(());
        }
        // The configuration document carries the ranking kind (saved vs
        // Other). Make it durable before the first sync so a fresh source is
        // never created by the legacy saved default.
        let kind_changed = match store.contact_source_kind(&account.id, source) {
            Ok(current) => current.as_deref() != Some(kind),
            Err(error) => {
                log::warn!(
                    "maintenance contacts for {} / {source}: read kind: {error}",
                    account.label
                );
                true
            }
        };
        if kind_changed
            && let Err(error) =
                store.upsert_contact_source_with_kind(&account.id, source, None, kind)
        {
            log::warn!(
                "maintenance contacts for {} / {source}: register kind: {error}",
                account.label
            );
            continue;
        }
        // Re-read under the pass: a disable or a permission failure may have
        // landed while history was running.
        let Ok(state) = store.contact_source_state(&account.id, source) else {
            continue;
        };
        if !state.enabled {
            continue;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Ok(ctx) = sessions.context(&account.id, remaining) else {
            continue;
        };
        let (ctx, _listener) = bounds.context_with_cancel(ctx);
        let mut session = match ctx.bound(config.providers.open(account, &ctx)).await {
            Ok(session) => session,
            Err(error) => {
                log::debug!(
                    "maintenance contacts for {}: {}",
                    account.label,
                    error.safe_message
                );
                continue;
            }
        };
        let Ok(service) = session.address_book_service() else {
            continue;
        };
        let budget = WorkBudget::new(
            crate::contacts::sync::CONTACTS_PAGE_SIZE,
            crate::contacts::sync::CONTACTS_MAX_PAGES,
            deadline,
        );
        match crate::contacts::sync::sync_slice_paged(
            &store,
            service.as_mut(),
            source,
            &ctx,
            budget,
            &scheduler,
        )
        .await
        {
            Ok(progress) => {
                let _ = sender.send(CoreEvent::ContactSyncProgress {
                    account: account.id.clone(),
                    source: source.clone(),
                    scanned: progress.scanned,
                    complete: progress.complete,
                });
            }
            Err(error) => log::debug!(
                "maintenance contacts for {} / {source}: {}",
                account.label,
                error.safe_message
            ),
        }
    }

    let _ = sender.send(CoreEvent::SnapshotChanged);
    Ok(())
}

/// Combine the account's cancellation (generation invalidation) with the
/// maintenance stop token. The returned token cancels the listener task.
pub(super) fn with_maintenance_cancel(
    mut ctx: OperationContext,
    maintenance: &Arc<CancellationToken>,
) -> (OperationContext, CancellationToken) {
    let combined = CancellationToken::new();
    let account = ctx.cancellation.clone();
    let maintenance = maintenance.clone();
    let out = combined.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = account.cancelled() => out.cancel(),
            _ = maintenance.cancelled() => out.cancel(),
            // The slice finished and its combined token was dropped/cancelled;
            // let this listener exit instead of lingering until process end.
            _ = out.cancelled() => {}
        }
    });
    ctx.cancellation = combined.clone();
    (ctx, combined)
}

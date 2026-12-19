//! Mail synchronization: whole-account passes, folder selection and paging, backfill of older mail, and the per-account sync pass.

use super::*;

/// Sync every account. One failing account emits an error but never stops the
/// others; unread rollups in the returned snapshot cover all of them.
pub async fn sync_all() -> Result<ModelSnapshot, String> {
    sync_all_with_bounds(&SyncBounds::default()).await
}

/// Sync every account within an optional overall deadline and stop token.
///
/// The public [`sync_all`] passes the default (interactive) bounds; background
/// maintenance supplies both so a per-account `SYNC_TIMEOUT` cannot outlive the
/// pass and a WorkManager stop reaches the in-flight provider call.
pub(super) async fn sync_all_with_bounds(bounds: &SyncBounds) -> Result<ModelSnapshot, String> {
    let _sync = SYNC_LOCK.lock().await;
    let (config, sessions, scheduler, accounts, sender) = {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        let accounts = state
            .store
            .accounts()
            .map_err(|error| format!("read accounts: {error}"))?;
        state.status = SyncStatus::Syncing;
        let config = state.config.clone();
        let sessions = state.sessions.clone();
        let scheduler = state.scheduler.clone();
        let sender = state.events.clone();
        (config, sessions, scheduler, accounts, sender)
    };

    let _ = sender.send(CoreEvent::SnapshotChanged);
    let (outcome, capabilities) =
        sync_accounts(&config, &sessions, &scheduler, &accounts, &sender, bounds).await;

    let status = finish_sync(accounts.len(), outcome, capabilities);
    // The account sync never visits non-special folders; if one is open,
    // refresh it too so manual refresh and pull-to-refresh update the view. A
    // bounded maintenance pass skips it: its budget belongs to learning, and
    // the visible folder is refreshed by the next interactive sync.
    if !bounds.is_bounded()
        && let Some(folder) = selected_other_folder()
        && let Err(error) = sync_folder_inner(&folder).await
    {
        log::warn!("refresh open folder {}: {error}", folder);
    }
    let snapshot = snapshot();
    let _ = sender.send(CoreEvent::SnapshotChanged);
    if let SyncStatus::Error(message) = status {
        return Err(message);
    }
    Ok(snapshot)
}

/// Sync one account by id. Unknown ids are an error; a failed connection is
/// reported through events and the returned snapshot's status.
pub async fn sync_account(id: &AccountId) -> Result<ModelSnapshot, String> {
    let _sync = SYNC_LOCK.lock().await;
    let (config, sessions, scheduler, account, sender) = {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        let account = state
            .store
            .accounts()
            .map_err(|error| format!("read accounts: {error}"))?
            .into_iter()
            .find(|account| &account.id == id)
            .ok_or_else(|| format!("unknown account {id}"))?;
        state.status = SyncStatus::Syncing;
        (
            state.config.clone(),
            state.sessions.clone(),
            state.scheduler.clone(),
            account,
            state.events.clone(),
        )
    };

    let _ = sender.send(CoreEvent::SnapshotChanged);
    let accounts = std::slice::from_ref(&account);
    let (outcome, capabilities) = sync_accounts(
        &config,
        &sessions,
        &scheduler,
        accounts,
        &sender,
        &SyncBounds::default(),
    )
    .await;

    let status = finish_sync(accounts.len(), outcome, capabilities);
    let snapshot = snapshot();
    let _ = sender.send(CoreEvent::SnapshotChanged);
    if let SyncStatus::Error(message) = status {
        return Err(message);
    }
    Ok(snapshot)
}

/// Sync one folder on demand. Used to open a non-special folder (a Gmail user
/// label or any "Other" IMAP folder, which the account sync deliberately
/// skips), and to refresh a destination folder after a move. Serialized with
/// account syncs through [`SYNC_LOCK`] so it cannot race SQLite writes.
pub async fn sync_folder(id: &FolderId) -> Result<ModelSnapshot, String> {
    let _sync = SYNC_LOCK.lock().await;
    sync_folder_inner(id).await
}

/// One-folder sync that assumes `SYNC_LOCK` is already held. Locates the
/// account and folder, connects, and runs the engine's one-folder sync with a
/// thread index seeded from the account's cached messages.
/// Bound a legacy IMAP transport operation by the operation context, so a
/// stalled server cannot hold the account gate past the deadline or survive
/// cancellation. Legacy paths return `String` errors, so this mirrors
/// [`OperationContext::bound`] rather than reusing it.
pub(super) async fn bounded_operation<T>(
    ctx: &OperationContext,
    future: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::select! {
        biased;
        _ = ctx.cancellation.cancelled() => Err("operation cancelled".to_string()),
        _ = tokio::time::sleep_until(ctx.deadline) => {
            Err("operation deadline exceeded".to_string())
        }
        result = future => result,
    }
}

/// Bound a provider outbox flush by the operation context. The flush records
/// per-row failures internally; only a stalled network call needs cutting, so a
/// deadline or cancellation surfaces as an error and leaves the rows durable
/// for the next pass.
pub(super) async fn bounded_flush(
    store: &Store,
    account: &Account,
    service: &mut dyn SubmissionService,
    ctx: &OperationContext,
) -> Result<send::OutboxReport, String> {
    tokio::select! {
        biased;
        _ = ctx.cancellation.cancelled() => Err("operation cancelled".to_string()),
        _ = tokio::time::sleep_until(ctx.deadline) => {
            Err("operation deadline exceeded".to_string())
        }
        result = send::flush_provider_outbox(store, account, service, ctx) => {
            result.map_err(|error| error.to_string())
        }
    }
}

/// Bound a draft push pass by the operation context, exactly like
/// [`bounded_flush`]: per-row failures are recorded on the rows, and a stalled
/// call is cut so the pushes stay durable for the next pass.
pub(super) async fn bounded_draft_push(
    store: &Store,
    account: &Account,
    service: &mut dyn crate::providers::DraftService,
    ctx: &OperationContext,
) -> Result<u32, String> {
    tokio::select! {
        biased;
        _ = ctx.cancellation.cancelled() => Err("operation cancelled".to_string()),
        _ = tokio::time::sleep_until(ctx.deadline) => {
            Err("operation deadline exceeded".to_string())
        }
        result = send::draft_sync::flush_draft_pushes(store, account, service, ctx) => {
            result.map_err(|error| error.to_string())
        }
    }
}

/// Bound a draft delete drain by the operation context, exactly like
/// [`bounded_draft_push`]: tombstones the drain cannot confirm stay queued
/// for the next pass.
pub(super) async fn bounded_draft_delete(
    store: &Store,
    account: &Account,
    service: &mut dyn crate::providers::DraftService,
    ctx: &OperationContext,
) -> Result<u32, String> {
    tokio::select! {
        biased;
        _ = ctx.cancellation.cancelled() => Err("operation cancelled".to_string()),
        _ = tokio::time::sleep_until(ctx.deadline) => {
            Err("operation deadline exceeded".to_string())
        }
        result = send::draft_sync::flush_draft_deletes(store, account, service, ctx) => {
            result.map_err(|error| error.to_string())
        }
    }
}

/// Bound a draft pull pass by the operation context, exactly like
/// [`bounded_draft_push`]: a stalled listing or fetch is cut so the merge
/// waits for the next pass instead of occupying the account gate.
pub(super) async fn bounded_draft_pull(
    store: &Store,
    account: &Account,
    service: &mut dyn crate::providers::DraftService,
    ctx: &OperationContext,
) -> Result<send::DraftPullReport, String> {
    tokio::select! {
        biased;
        _ = ctx.cancellation.cancelled() => Err("operation cancelled".to_string()),
        _ = tokio::time::sleep_until(ctx.deadline) => {
            Err("operation deadline exceeded".to_string())
        }
        result = send::draft_sync::pull_drafts(store, account, service, ctx) => {
            result
        }
    }
}

pub(super) async fn sync_folder_inner(id: &FolderId) -> Result<ModelSnapshot, String> {
    let (config, account, folder, ctx, scheduler, sender) = {
        let guard = lock_state();
        let state = guard
            .as_ref()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        let (account, folder) = locate_folder(&state.store, id)?;
        let ctx = state.sessions.context(&account.id, SYNC_TIMEOUT).ok();
        (
            state.config.clone(),
            account,
            folder,
            ctx,
            state.scheduler.clone(),
            state.events.clone(),
        )
    };
    let Some(ctx) = ctx else {
        return Err(not_initialized_message());
    };

    let store = Store::open(database_path(&config.data_dir))
        .map_err(|error| format!("open folder store: {error}"))?;
    // Hold the account's gate for the whole remote-read/apply sequence so a
    // concurrent mutation for the same account cannot interleave it.
    let operation = {
        let account = account.clone();
        let folder = folder.clone();
        let config = config.clone();
        let store = store;
        async move {
            let mut transport = config
                .transport
                .imap(&account)
                .await
                .map_err(|error| format!("{}: {error}", account.label))?;
            let remote = RemoteFolder {
                name: folder.name.clone(),
                delimiter: folder.delimiter.clone(),
                kind: folder.kind,
                selectable: true,
            };
            let mut threads = ThreadAssigner::from_messages(
                &store
                    .messages_for_account(&account.id)
                    .map_err(|error| format!("read thread index: {error}"))?,
            );
            crate::sync::engine::sync_folder(
                &store,
                &account,
                transport.as_mut(),
                &remote,
                &folder,
                SYNC_WINDOW,
                &mut threads,
            )
            .await
            .map(|_| ())
        }
    };
    scheduler
        .run_interactive(&ctx, bounded_operation(&ctx, operation))
        .await
        .map_err(scheduler_message)??;

    let _ = sender.send(CoreEvent::SnapshotChanged);
    Ok(snapshot())
}

/// The currently selected folder when it is one the account sync never visits,
/// so a manual refresh can sync it too.
pub(super) fn selected_other_folder() -> Option<FolderId> {
    let guard = lock_state();
    let state = guard.as_ref()?;
    let folder = state.selected_folder.as_ref()?;
    let (_, row) = locate_folder(&state.store, folder).ok()?;
    (row.kind == FolderKind::Other).then(|| folder.clone())
}

/// Select a folder and reset the conversation page. Non-special folders are
/// synced on first open ("other folders sync when opened"); a network failure
/// is logged and the cached snapshot is returned rather than failing the
/// selection.
pub async fn select_folder(id: &FolderId) -> Result<ModelSnapshot, String> {
    let sender;
    let needs_sync = {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        state.selected_folder = Some(id.clone());
        state.unified_selected = false;
        state.conversation_limit = INITIAL_PAGE;
        if let Err(error) = state.store.record_folder_open(id, now_unix()) {
            log::debug!("record folder open {id}: {error}");
        }
        state.invalidate_open();
        state.selected_conversation = None;
        state.server_more = None;
        let needs_sync = locate_folder(&state.store, id).is_ok_and(|(_, folder)| {
            folder.kind == FolderKind::Other
                && (folder.uidnext.is_none()
                    || state
                        .store
                        .messages(id, 1, None)
                        .map(|messages| messages.is_empty())
                        .unwrap_or(true))
        });
        sender = state.events.clone();
        needs_sync
    };
    let _ = sender.send(CoreEvent::SnapshotChanged);

    if needs_sync && let Err(error) = sync_folder(id).await {
        log::warn!("sync newly opened folder {}: {error}", id);
    }
    Ok(snapshot())
}

/// Select the merged inbox across every account and reset the page.
pub async fn select_unified() -> Result<ModelSnapshot, String> {
    let sender;
    {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;
        state.selected_folder = None;
        state.unified_selected = true;
        state.conversation_limit = INITIAL_PAGE;
        state.invalidate_open();
        state.selected_conversation = None;
        state.server_more = None;
        sender = state.events.clone();
    }
    let _ = sender.send(CoreEvent::SnapshotChanged);
    Ok(snapshot())
}

/// Extend the visible conversation list by one page. Cached rows are used
/// first; when the cache is exhausted the next older headers are backfilled
/// from the server through the injected transport.
pub async fn load_older(folder: &FolderId) -> Result<ModelSnapshot, String> {
    let (request, sender) = {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;

        state.unified_selected = false;
        if state.selected_folder.as_ref() != Some(folder) {
            state.selected_folder = Some(folder.clone());
            state.conversation_limit = INITIAL_PAGE;
            state.invalidate_open();
            state.selected_conversation = None;
            state.server_more = None;
        }

        let limit = state.conversation_limit.max(1);
        let candidate_limit = limit.saturating_add(PAGE_SIZE);
        let candidate = state
            .store
            .conversations(folder, candidate_limit, None)
            .map_err(|error| format!("read conversations: {error}"))?;

        if candidate.len() > limit as usize {
            state.conversation_limit = candidate.len() as u32;
            (None, state.events.clone())
        } else {
            let (account, folder_row) = locate_folder(&state.store, folder)?;
            let oldest = state
                .store
                .oldest_uid_in_folder(folder)
                .map_err(|error| format!("read oldest uid: {error}"))?;
            // The context and gate are captured here (under the state lock) so
            // the backfill can run through `AccountScheduler` exactly like a
            // sync page, after every lock is released.
            let ctx = state
                .sessions
                .context(&account.id, SYNC_TIMEOUT)
                .map_err(|error| error.safe_message)?;
            let sender = state.events.clone();
            (
                Some(BackfillRequest {
                    config: state.config.clone(),
                    account,
                    folder: folder_row,
                    oldest,
                    limit,
                    ctx,
                    scheduler: state.scheduler.clone(),
                }),
                sender,
            )
        }
    };

    let Some(request) = request else {
        let _ = sender.send(CoreEvent::SnapshotChanged);
        return Ok(snapshot());
    };

    let store = Store::open(database_path(&request.config.data_dir))
        .map_err(|error| format!("open backfill store: {error}"))?;

    // The backfill reads remote headers and durably upserts them, so it holds
    // the account's gate like a sync pass: a concurrent mutation cannot
    // interleave its read/apply, and a stale page cannot reverse a mutation
    // that already completed. (The provider contract has no neutral
    // "older-than-UID" read; see the note on [`backfill_older`].)
    let BackfillRequest {
        config,
        account,
        folder: backfill_folder,
        oldest,
        limit,
        ctx,
        scheduler,
    } = request;
    let operation = bounded_operation(
        &ctx,
        backfill_older(&config, &store, &account, &backfill_folder, oldest),
    );
    let outcome = scheduler
        .run_interactive(&ctx, operation)
        .await
        .map_err(scheduler_message)
        .and_then(|stored| stored);

    match outcome {
        Ok((stored, server_more)) => {
            let mut guard = lock_state();
            if let Some(state) = guard.as_mut()
                && state.selected_folder.as_ref() == Some(&backfill_folder.id)
                && state.conversation_limit == limit
            {
                state.conversation_limit = state.conversation_limit.saturating_add(stored as u32);
                state.server_more = Some(server_more);
            }
            drop(guard);
            let _ = sender.send(CoreEvent::SnapshotChanged);
            Ok(snapshot())
        }
        Err(error) => {
            let _ = sender.send(CoreEvent::Error(error.clone()));
            let _ = sender.send(CoreEvent::SnapshotChanged);
            Err(error)
        }
    }
}

/// Extend the merged inbox by one cached page. Cross-account server backfill
/// is deferred for now, so this only grows the local merged list.
pub async fn load_older_unified() -> Result<ModelSnapshot, String> {
    let sender = {
        let mut guard = lock_state();
        let state = guard
            .as_mut()
            .ok_or_else(|| "pige api is not initialized".to_string())?;

        if !state.unified_selected {
            None
        } else {
            let limit = state.conversation_limit.max(1);
            let candidate_limit = limit.saturating_add(PAGE_SIZE);
            let candidate = state
                .store
                .unified_conversations(candidate_limit)
                .map_err(|error| format!("read unified conversations: {error}"))?;
            if candidate.len() > limit as usize {
                state.conversation_limit = candidate.len() as u32;
            }
            Some(state.events.clone())
        }
    };

    if let Some(sender) = sender {
        let _ = sender.send(CoreEvent::SnapshotChanged);
    }
    Ok(snapshot())
}

pub(super) struct BackfillRequest {
    config: Config,
    account: Account,
    folder: Folder,
    oldest: Option<Uid>,
    /// Visible page size when the backfill started; used to detect a selection
    /// or paging change while the network wait was in flight.
    limit: u32,
    /// The account-bound context whose gate the backfill runs under.
    ctx: OperationContext,
    scheduler: Arc<AccountScheduler>,
}

pub(super) fn locate_folder(store: &Store, id: &FolderId) -> Result<(Account, Folder), String> {
    for account in store
        .accounts()
        .map_err(|error| format!("read accounts: {error}"))?
    {
        let folders = store
            .folders(&account.id)
            .map_err(|error| format!("read folders: {error}"))?;
        if let Some(folder) = folders.into_iter().find(|folder| &folder.id == id) {
            return Ok((account, folder));
        }
    }
    Err(format!("unknown folder {id}"))
}

/// Fetch up to one page of headers below `oldest`, storing them with the sync
/// engine's temporary per-message thread ids. Returns `(stored, server_more)`.
///
/// **Contract gap (F8 follow-up).** This is the one remaining mail read that
/// still speaks the protocol transport directly. The provider contract has no
/// neutral "older page" primitive: [`SyncService`](crate::providers::SyncService)
/// pages *newer* mail from a durable cursor, and
/// [`MailboxService::history`](crate::providers::MailboxService::history) is a
/// newest-first crawl across every mailbox that cannot target one collection
/// below a UID or UIDVALIDITY. The caller gates this call under
/// `AccountScheduler`, so it cannot interleave a mutation, but it should
/// eventually route through the boundary.
///
/// The minimal neutral addition would be a mailbox-scoped history request, for
/// example:
///
/// ```ignore
/// // In HistoryRequest (F1-owned), add an optional collection scope and an
/// // exclusive "older than" bound in provider-neutral terms:
/// pub struct HistoryRequest {
///     pub cursor: Option<ProviderCursor>,
///     pub page_size: u32,
///     pub collection: Option<RemoteCollectionId>,
///     pub before: Option<RemoteMessageId>, // "strictly older than this message"
/// }
/// ```
///
/// With `collection` set and `before` naming the oldest cached message, the
/// adapter can translate the bound into its own UID space internally (and
/// reject a UIDVALIDITY change as `CursorInvalid`) without the application ever
/// inventing a UID. That request shape is an F1 contract change and out of this
/// task's file scope.
pub(super) async fn backfill_older(
    config: &Config,
    store: &Store,
    account: &Account,
    folder: &Folder,
    oldest: Option<Uid>,
) -> Result<(usize, bool), String> {
    let mut transport = config
        .transport
        .imap(account)
        .await
        .map_err(|error| format!("{}: {error}", account.label))?;

    let remote = RemoteFolder {
        name: folder.name.clone(),
        delimiter: folder.delimiter.clone(),
        kind: folder.kind,
        selectable: true,
    };
    let state = transport
        .select(&remote)
        .await
        .map_err(|error| format!("select {}: {error}", folder.name))?;

    if let Some(prior) = folder.uidvalidity
        && prior != state.uidvalidity
    {
        return Err(
            "folder changed on the server; run a sync before loading older mail".to_string(),
        );
    }
    let uidvalidity = state.uidvalidity;

    // Fetch one extra message so `server_more` is known without another round
    // trip. The range walk handles sparse UIDs, not just dense UID sequences.
    //
    // With no cached mail (a folder opened before its first sync), start at the
    // server's UIDNEXT high-water mark so paging can bootstrap an empty folder
    // instead of failing forever; the top UID is included in that case.
    let (ceiling, mut cursor, include_ceiling) = match oldest {
        Some(uid) => (uid.0, uid.0.saturating_sub(1), false),
        None => {
            let top = state.uidnext.saturating_sub(1);
            (top, top, true)
        }
    };
    let want = PAGE_SIZE as usize;
    let mut found = Vec::new();
    while found.len() <= want && cursor >= 1 {
        let remaining = (want + 1 - found.len()) as u32;
        let from = cursor.saturating_sub(remaining.saturating_sub(1)).max(1);
        let batch = transport
            .fetch_headers(UidRange {
                from: Uid(from),
                to: Uid(cursor),
            })
            .await
            .map_err(|error| format!("fetch older in {}: {error}", folder.name))?;
        found.extend(batch.into_iter().filter(|message| {
            if include_ceiling {
                message.uid.0 <= ceiling
            } else {
                message.uid.0 < ceiling
            }
        }));
        if from == 1 {
            break;
        }
        cursor = from - 1;
    }

    found.sort_unstable_by_key(|message| Reverse(message.uid));
    let server_more = found.len() > want;
    found.truncate(want);
    // References point backwards, so assignment must see the oldest message
    // first. Upsert order does not matter because rows are keyed naturally.
    found.sort_unstable_by_key(|message| message.uid);

    let mut threads = ThreadAssigner::from_messages(
        &store
            .messages_for_account(&account.id)
            .map_err(|error| format!("read thread index: {error}"))?,
    );

    for message in &found {
        let crate::transport::RemoteMessage {
            uid,
            header,
            flags,
            size,
        } = message.clone();
        let mut header = header;
        header.size = size;
        let remote_id = ImapCoords::new(folder.name.clone(), uidvalidity, uid).encode();
        // A re-page of an already-cached UID reuses its local content id.
        let id = store
            .remote_message_for(
                &account.id,
                crate::providers::IMAP_SMTP_PROVIDER,
                &remote_id,
            )
            .map_err(|error| format!("read remote older {}: {error}", folder.name))?
            .unwrap_or_else(MessageId::new);
        let participants = participants_of(&header);
        let thread_id = threads.assign(&account.id, &header, header.date, &participants);
        for (from, into) in threads.take_merges() {
            store
                .merge_threads(&account.id, &from, &into)
                .map_err(|error| format!("merge older {}: {error}", folder.name))?;
        }
        let stored = StoredMessage {
            id: id.clone(),
            account_id: account.id.clone(),
            folder_id: Some(folder.id.clone()),
            uid: Some(uid),
            uidvalidity: Some(uidvalidity),
            header,
            flags,
            thread_id,
            snippet: String::new(),
            has_attachments: false,
        };
        store
            .upsert_message(&stored)
            .map_err(|error| format!("store older {}: {error}", folder.name))?;
        store
            .set_remote_message(
                &account.id,
                crate::providers::IMAP_SMTP_PROVIDER,
                &remote_id,
                &id,
            )
            .map_err(|error| format!("map older {}: {error}", folder.name))?;
    }

    // Older headers can carry unread flags, so refresh the folder rollups too.
    let all = store
        .messages(&folder.id, u32::MAX, None)
        .map_err(|error| format!("read {}: {error}", folder.name))?;
    let unread = all.iter().filter(|message| !message.flags.seen).count() as u32;
    let mut updated = folder.clone();
    updated.unread = unread;
    updated.total = state.exists;
    updated.uidvalidity = Some(uidvalidity);
    // Record the high-water mark so a later paging call (and the open-sync
    // guard) treats this folder as synced.
    updated.uidnext = Some(state.uidnext);
    store
        .upsert_folder(&updated)
        .map_err(|error| format!("store folder {}: {error}", folder.name))?;

    Ok((found.len(), server_more))
}

pub(super) struct SyncOutcome {
    succeeded: usize,
    failed: usize,
    last_error: Option<String>,
}

/// Run the per-account loop. The helper opens its own connection so the global
/// state lock is never held across network awaits. Returns the outcome plus the
/// capabilities observed for each successfully synced account.
pub(super) async fn sync_accounts(
    config: &Config,
    sessions: &crate::auth::AccountSessionManager,
    scheduler: &AccountScheduler,
    accounts: &[Account],
    sender: &broadcast::Sender<CoreEvent>,
    bounds: &SyncBounds,
) -> (SyncOutcome, Vec<(AccountId, ProviderCapabilities)>) {
    let store = match Store::open(database_path(&config.data_dir)) {
        Ok(store) => store,
        Err(error) => {
            let message = format!("open sync store: {error}");
            for account in accounts {
                let _ = sender.send(CoreEvent::SyncStarted {
                    account: account.id.clone(),
                });
                let _ = sender.send(CoreEvent::Error(format!("{}: {message}", account.label)));
                let _ = sender.send(CoreEvent::SyncFinished {
                    account: account.id.clone(),
                    new_mail: 0,
                });
            }
            let _ = sender.send(CoreEvent::SnapshotChanged);
            return (
                SyncOutcome {
                    succeeded: 0,
                    failed: accounts.len(),
                    last_error: Some(message),
                },
                Vec::new(),
            );
        }
    };

    let mut outcome = SyncOutcome {
        succeeded: 0,
        failed: 0,
        last_error: None,
    };
    let mut capabilities = Vec::new();

    // Accounts sync side by side (a few at a time), so one slow or
    // unreachable server does not hold every other account's mail back. Each
    // account still takes its own scheduler gate page by page.
    let remaining = std::sync::atomic::AtomicUsize::new(accounts.len());
    let mut passes = Vec::with_capacity(accounts.len());
    for account in accounts {
        let store = &store;
        let remaining = &remaining;
        passes.push(async move {
            if bounds.stopped() {
                remaining.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                return None;
            }
            let _ = sender.send(CoreEvent::SyncStarted {
                account: account.id.clone(),
            });
            let result = sync_one(
                store, config, sessions, scheduler, account, sender, bounds, remaining,
            )
            .await;
            let _ = sender.send(CoreEvent::SnapshotChanged);
            Some((account.id.clone(), result))
        });
    }
    let results: Vec<(AccountId, Result<ProviderCapabilities, String>)> =
        futures::stream::iter(passes)
            .buffer_unordered(MAX_CONCURRENT_ACCOUNT_SYNCS)
            .filter_map(std::future::ready)
            .collect()
            .await;

    for (account_id, result) in results {
        match result {
            Ok(caps) => {
                outcome.succeeded += 1;
                capabilities.push((account_id, caps));
            }
            Err(message) => {
                outcome.failed += 1;
                outcome.last_error = Some(message.clone());
                let _ = sender.send(CoreEvent::Error(message));
                let _ = sender.send(CoreEvent::SyncFinished {
                    account: account_id,
                    new_mail: 0,
                });
            }
        }
    }
    let _ = sender.send(CoreEvent::SnapshotChanged);

    (outcome, capabilities)
}

/// Secondary work (folders other than Inbox and Sent, the Drafts pull) runs
/// every this-many syncs at the user's interval, and never more often than
/// every 15 minutes.
pub(super) const SECONDARY_SYNC_EVERY: u64 = 3;
pub(super) const MIN_SECONDARY_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(15 * 60);

/// How often secondary sync work runs for the user's sync interval.
pub(super) fn secondary_interval(sync_minutes: u16) -> std::time::Duration {
    std::time::Duration::from_secs(u64::from(sync_minutes) * 60 * SECONDARY_SYNC_EVERY)
        .max(MIN_SECONDARY_INTERVAL)
}
pub(super) static LAST_DRAFT_PULL: Mutex<Option<HashMap<AccountId, std::time::Instant>>> =
    Mutex::new(None);

pub(super) fn draft_pull_due(account: &AccountId, interval: std::time::Duration) -> bool {
    let guard = LAST_DRAFT_PULL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .as_ref()
        .and_then(|pulls| pulls.get(account))
        .is_none_or(|last| last.elapsed() >= interval)
}

pub(super) fn mark_draft_pull(account: &AccountId) {
    let mut guard = LAST_DRAFT_PULL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .get_or_insert_with(HashMap::new)
        .insert(account.clone(), std::time::Instant::now());
}

/// Accounts synced at once by [`sync_accounts`].
pub(super) const MAX_CONCURRENT_ACCOUNT_SYNCS: usize = 3;

// `remaining` counts accounts whose mail phase is unfinished, so the last one
// to finish clears the spinner before its best-effort body warm-up.
#[allow(clippy::too_many_arguments)]
pub(super) async fn sync_one(
    store: &Store,
    config: &Config,
    sessions: &crate::auth::AccountSessionManager,
    scheduler: &AccountScheduler,
    account: &Account,
    sender: &broadcast::Sender<CoreEvent>,
    bounds: &SyncBounds,
    remaining: &std::sync::atomic::AtomicUsize,
) -> Result<ProviderCapabilities, String> {
    // A bounded pass caps this account's context at the pass deadline instead
    // of the interactive 60s. A missing or cancelled session means the account
    // was removed or invalidated; report it as unreachable rather than syncing.
    let timeout = bounds.remaining(SYNC_TIMEOUT);
    if timeout.is_zero() {
        return Err(format!("{}: {RECONNECT_ERROR}", account.label));
    }
    let Ok(ctx) = sessions.context(&account.id, timeout) else {
        return Err(format!("{}: {RECONNECT_ERROR}", account.label));
    };
    let (ctx, _listener) = bounds.context_with_cancel(ctx);
    let sync_started = std::time::Instant::now();
    let secondary = secondary_interval(
        lock_state()
            .as_ref()
            .map_or(crate::settings::DEFAULT_SYNC_MINUTES, |state| {
                state.config_doc.settings.sync_minutes
            }),
    );
    log::info!("sync {}: started", account.id);

    // Mail pages take the account gate one page at a time (read through
    // commit), so a page can never reverse a mutation, while a user's archive
    // or mark-read queued during the pass runs between pages instead of
    // waiting for the whole pass. Each committed page refreshes the UI, so
    // the Inbox (paged first) shows before slower folders are read.
    let providers = config.providers.clone();
    let target = account.clone();
    let sync_ctx = ctx.clone();
    let notify_page = || {
        let _ = sender.send(CoreEvent::SnapshotChanged);
    };
    let inner: Result<_, String> = async {
        let mut session = sync_ctx
            .bound(providers.open(&target, &sync_ctx))
            .await
            .map_err(|error| error.safe_message)?;
        let capabilities = session.capabilities;
        let budget = WorkBudget::new(SYNC_WINDOW, SYNC_PAGES, sync_ctx.deadline)
            .with_secondary_interval(secondary);
        let report = provider_sync_account_paced(
            store,
            &mut session,
            &sync_ctx,
            budget,
            Pacing {
                scheduler: Some(scheduler),
                on_page: Some(&notify_page),
            },
        )
        .await
        .map_err(|error| error.to_string())?;

        // Outbox delivery and draft sync hold the gate as one unit.
        let outbox_errors = scheduler
            .run_interactive(&sync_ctx, async {
                // Deliver queued mail through the same provider session. A
                // cancelled/expired context or an unreachable provider leaves the
                // rows durable for the next pass; accepted rows only retry the Sent
                // copy, never delivery.
                let mut outbox_errors = Vec::new();
                let has_pending = store
                    .outbox_pending(&target.id)
                    .is_ok_and(|pending| !pending.is_empty());
                if has_pending && let Some(service) = session.submission.as_mut() {
                    match bounded_flush(store, &target, service.as_mut(), &sync_ctx).await {
                        Ok(outbox) => outbox_errors.extend(outbox.errors),
                        Err(error) => outbox_errors.push(error),
                    }
                }

                // Drafts saved while offline push once the provider is reachable
                // again, through the same gate and the same once-per-pass rule as
                // the outbox flush. `Uncertain` rows are submissions, not drafts,
                // and are never touched here.
                let has_draft_pushes = store
                    .outbox_drafts(Some(&target.id))
                    .is_ok_and(|drafts| drafts.iter().any(|entry| entry.draft.needs_push()));
                if has_draft_pushes && let Some(drafts) = session.drafts.as_mut() {
                    match bounded_draft_push(store, &target, drafts.as_mut(), &sync_ctx).await {
                        Ok(pushed) if pushed > 0 => {
                            log::debug!("pushed {pushed} draft(s) for {}", target.label);
                        }
                        Ok(_) => {}
                        Err(error) => outbox_errors.push(error),
                    }
                }

                // Two-way draft reconciliation: with the push pass done, drain
                // any discards that could not reach the provider earlier, then
                // merge the provider's Drafts store into the outbox. Imported rows
                // land already synced and pulled rows stay synced, so nothing the
                // pull reconciled is ever pushed straight back.
                if let Some(drafts) = session.drafts.as_mut() {
                    match bounded_draft_delete(store, &target, drafts.as_mut(), &sync_ctx).await {
                        Ok(removed) if removed > 0 => {
                            log::debug!(
                                "deleted {removed} discarded draft(s) for {}",
                                target.label
                            );
                        }
                        Ok(_) => {}
                        Err(error) => outbox_errors.push(error),
                    }
                    // The pull lists the provider's Drafts over its own
                    // connection (a second login on IMAP), so it runs only
                    // every few syncs unless this pass pushed drafts.
                    let pull_due = has_draft_pushes || draft_pull_due(&target.id, secondary);
                    let pulled = if pull_due {
                        Some(bounded_draft_pull(store, &target, drafts.as_mut(), &sync_ctx).await)
                    } else {
                        None
                    };
                    if let Some(result) = pulled {
                        if result.is_ok() {
                            mark_draft_pull(&target.id);
                        }
                        match result {
                            Ok(report) if report.any() => {
                                log::debug!(
                                    "draft pull for {}: imported {} updated {} removed {}",
                                    target.label,
                                    report.imported,
                                    report.updated,
                                    report.removed
                                );
                            }
                            Ok(_) => {}
                            Err(error) => outbox_errors.push(error),
                        }
                    }
                }
                outbox_errors
            })
            .await
            // Out of time for the outbox: the rows stay queued for the next
            // pass, and the mail report (with its notifications) still lands.
            .unwrap_or_else(|error| vec![scheduler_message(error)]);
        Ok((report, capabilities, outbox_errors, session))
    }
    .await;
    let (report, capabilities, outbox_errors, mut session) = inner.map_err(|error| {
        log::warn!(
            "sync {}: failed after {:.1}s: {error}",
            account.id,
            sync_started.elapsed().as_secs_f32()
        );
        format!("{}: {error}", account.label)
    })?;
    log::info!(
        "sync {}: mail pages done in {:.1}s, {} new in Inbox, {} errors",
        account.id,
        sync_started.elapsed().as_secs_f32(),
        report.new_inbox.len(),
        report.errors.len()
    );
    for error in report.errors.iter().chain(outbox_errors.iter()) {
        log::warn!("sync {}: {error}", account.id);
    }

    // After the visible-window sync, learn one bounded slice of header history
    // using the session that is already open, so background learning never
    // amplifies provider connections. A bounded maintenance pass skips this:
    // it runs its own reserved history slice after the mail phase, so doing it
    // here would spend the contact budget twice. The interactive gate is
    // released now; the paged history path re-takes it per page and yields
    // between pages. History never inserts headers into the visible mailbox
    // cache or notifies, and a history failure must not fail the user-visible
    // sync.
    if !bounds.is_bounded()
        && capabilities.mailbox
        && let Some(mailbox) = session.mailbox.as_mut()
        && let Ok(history_ctx) =
            sessions.context(&account.id, crate::sync::history::HISTORY_SLICE_TIMEOUT)
    {
        match crate::sync::history::learn_background_slice(
            store,
            mailbox.as_mut(),
            &history_ctx,
            crate::sync::history::background_budget(),
            scheduler,
        )
        .await
        {
            Ok(progress) => log::info!(
                "sync {}: history slice scanned {} complete {} at {:.1}s",
                account.id,
                progress.scanned,
                progress.complete,
                sync_started.elapsed().as_secs_f32()
            ),
            Err(error) => log::debug!(
                "history learning for {}: {}",
                account.label,
                error.safe_message
            ),
        }
    }

    // The provider page reports each collection's server total but not its
    // unread rollup, so recompute `unread` locally from the cached flags. This
    // keeps the navigation rail's counts correct after an ordinary sync without
    // touching the server-reported total that paging compares against.
    if let Ok(folders) = store.folders(&account.id) {
        for folder in folders {
            if let Err(error) = store.recompute_folder_unread(&folder.id) {
                log::warn!("recompute unread for {}: {error}", folder.id);
            }
        }
    }

    // The mail phase is finished for the last account; clear the spinner
    // before the notification snapshot reaches the UI. Body prefetch is a
    // best-effort warm-up after this point and must not keep the UI busy.
    // `finish_sync` still owns the final status (including errors).
    if remaining.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 1 {
        if let Some(state) = lock_state().as_mut() {
            state.status = SyncStatus::Idle;
        }
        let _ = sender.send(CoreEvent::SnapshotChanged);
    }

    // The in-app event always fires so the list refreshes; only the OS
    // notification is suppressed when the user has turned notifications off.
    let notify_new_mail = {
        let guard = lock_state();
        guard
            .as_ref()
            .is_none_or(|state| state.config_doc.settings.notifications)
    };
    for mail in &report.new_inbox {
        if notify_new_mail {
            config.notifier.notify(mail);
        }
        let _ = sender.send(CoreEvent::NewMail(mail.clone()));
    }
    for error in report.errors.iter().chain(outbox_errors.iter()) {
        let _ = sender.send(CoreEvent::Error(format!("{}: {error}", account.label)));
    }

    let _ = sender.send(CoreEvent::SyncFinished {
        account: account.id.clone(),
        new_mail: report.new_inbox.len(),
    });

    // Notify-first: with the session still open, warm the bodies the pass
    // just delivered so a notification tap opens a cached message.
    if !report.new_inbox.is_empty() {
        prefetch_new_mail(
            store,
            scheduler,
            account,
            &mut session,
            &ctx,
            &report.new_inbox,
        )
        .await;
    }
    Ok(capabilities)
}

/// Update status and re-seed the selection after a sync. Called without any
/// lock held; the caller emits the final snapshot notification.
pub(super) fn finish_sync(
    attempted: usize,
    outcome: SyncOutcome,
    capabilities: Vec<(AccountId, ProviderCapabilities)>,
) -> SyncStatus {
    let status = if outcome.failed == 0 || outcome.succeeded > 0 || attempted == 0 {
        SyncStatus::Idle
    } else {
        SyncStatus::Error(
            outcome
                .last_error
                .unwrap_or_else(|| "sync failed".to_string()),
        )
    };

    let mut guard = lock_state();
    if let Some(state) = guard.as_mut() {
        state.status = status.clone();
        state.server_more = None;
        for (account, caps) in capabilities {
            state.capabilities.insert(account, caps);
        }
        state.ensure_selection();
    }
    status
}

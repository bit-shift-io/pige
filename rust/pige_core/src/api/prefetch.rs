//! Background warm-up of message bodies so mail opens without a download.

use super::*;

/// Quietly cache likely-to-be-read Inbox bodies, newest first, with bounded
/// connections. Runs in the foreground shells and in Android's background
/// maintenance pass.
pub async fn prefetch_bodies() {
    let Ok(_prefetch) = PREFETCH_LOCK.try_lock() else {
        return;
    };
    let (config, sessions, scheduler, candidates, generation) = {
        let guard = lock_state();
        let Some(state) = guard.as_ref() else { return };
        if !state.config_doc.settings.prefetch_bodies {
            return;
        }
        match state.store.prefetch_stats() {
            Ok(stats) => log::info!("prefetch: {stats}"),
            Err(error) => log::warn!("prefetch stats: {error}"),
        }
        let candidates = match state
            .store
            .prefetch_candidates(MAX_BODY_BYTES, PREFETCH_LIMIT)
        {
            Ok(candidates) => candidates,
            Err(error) => {
                log::warn!("prefetch candidates: {error}");
                return;
            }
        };
        (
            state.config.clone(),
            state.sessions.clone(),
            state.scheduler.clone(),
            candidates,
            state.prefetch_generation,
        )
    };
    log::info!(
        "prefetch: {} uncached inbox bodies to fetch",
        candidates.len()
    );
    if candidates.is_empty() {
        return;
    }
    let store = match Store::open(database_path(&config.data_dir)) {
        Ok(store) => store,
        Err(error) => {
            log::warn!("open prefetch cache: {error}");
            return;
        }
    };
    // One authenticated session for the whole per-account batch: opening a
    // session per candidate amplified a prefetch pass into hundreds of logins,
    // which Gmail's per-account connection limit rejects outright. The batch
    // reuses the session; only the (unauthenticated) durable caching stays
    // per candidate.
    let mut groups = HashMap::<AccountId, Vec<_>>::new();
    for candidate in candidates {
        groups
            .entry(candidate.account_id.clone())
            .or_default()
            .push(candidate);
    }
    futures::stream::iter(groups)
        .map(|(account_id, candidates)| {
            let store = &store;
            let config = &config;
            let sessions = &sessions;
            let scheduler = &scheduler;
            async move {
                let result: Result<(), String> = async {
                    let account = find_account(store, &account_id)?;
                    let ctx = sessions
                        .context(&account_id, INTERACTIVE_TIMEOUT)
                        .map_err(|error| error.safe_message)?;
                    let providers = config.providers.clone();
                    let mut session = open_session(&providers, &account, &ctx).await?;
                    let total = candidates.len();
                    let (mut fetched, mut failed) = (0usize, 0usize);
                    let started = std::time::Instant::now();
                    for candidate in candidates {
                        // A removed/replaced account or reset invalidates this batch.
                        {
                            let guard = lock_state();
                            let Some(state) = guard.as_ref() else { break };
                            if generation != state.prefetch_generation
                                || !state.config_doc.settings.prefetch_bodies
                            {
                                break;
                            }
                            if !prefetch_candidate_is_current(state, &candidate) {
                                continue;
                            }
                        }
                        match store.body(&candidate.message_id) {
                            Ok(Some(_)) => continue,
                            Ok(None) => {}
                            Err(error) => {
                                log::warn!("prefetch cache check: {error}");
                                continue;
                            }
                        }
                        // The remote mapping names the body fetch; a message with
                        // no provider identity cannot be prefetched.
                        let Ok(remote) = store.remote_message(&account_id, &candidate.message_id)
                        else {
                            continue;
                        };
                        // Wait our turn behind sync pages (the gate is FIFO, so an
                        // interactive open still goes first), then give this one
                        // body its own deadline: one 30 s budget shared by a whole
                        // batch timed out everything after the first few bodies
                        // on a slow connection.
                        let wait = match sessions.context(&account_id, PREFETCH_GATE_WAIT) {
                            Ok(wait) => wait,
                            Err(error) => return Err(error.safe_message),
                        };
                        let waited = std::time::Instant::now();
                        let _gate = match scheduler.acquire_page(&wait).await {
                            Ok(gate) => gate,
                            Err(error) => {
                                log::info!(
                                    "prefetch {account_id}: gave up waiting for sync: {}",
                                    scheduler_message(error)
                                );
                                break;
                            }
                        };
                        let fetch = match sessions.context(&account_id, INTERACTIVE_TIMEOUT) {
                            Ok(fetch) => fetch,
                            Err(error) => return Err(error.safe_message),
                        };
                        let fetch_started = std::time::Instant::now();
                        let content =
                            match body::fetch_body_with(&mut session, &fetch, &remote).await {
                                Ok(content) => content,
                                Err(error) => {
                                    failed += 1;
                                    log::warn!("prefetch {}: {error}", candidate.message_id);
                                    if failed >= PREFETCH_MAX_FAILURES {
                                        // A dead connection fails every read;
                                        // stop and let the next pass reconnect.
                                        break;
                                    }
                                    continue;
                                }
                            };
                        fetched += 1;
                        log::debug!(
                            "prefetch {account_id}: {fetched}/{total} after {:.1}s waiting for the account, {:.1}s fetching",
                            (fetch_started - waited).as_secs_f32(),
                            fetch_started.elapsed().as_secs_f32()
                        );
                        // Revalidate and cache atomically with respect to reset/removal.
                        let guard = lock_state();
                        if let Some(state) = guard.as_ref()
                            && generation == state.prefetch_generation
                            && prefetch_candidate_is_current(state, &candidate)
                        {
                            body::cache_body_content(&state.store, &candidate.message_id, &content);
                        }
                    }
                    log::info!(
                        "prefetch {account_id}: {fetched} of {total} bodies cached, {failed} failed, {:.1}s",
                        started.elapsed().as_secs_f32()
                    );
                    Ok(())
                }
                .await;
                if let Err(error) = result {
                    log::warn!("prefetch {account_id}: {error}");
                }
            }
        })
        .buffer_unordered(PREFETCH_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
}

/// How many newly-arrived bodies one sync pass downloads. A burst still
/// notifies and lists every message; only the warm-open guarantee is capped.
pub(super) const NEW_MAIL_PREFETCH_LIMIT: usize = 10;

/// Download the bodies the sync pass just delivered, so a notification tap
/// opens a cached message. Notify-first: the caller has already emitted
/// `NewMail` and `SyncFinished`. Best-effort — every failure is logged and
/// swallowed, and the sync `ctx` (deadline + cancellation) bounds each read.
pub(super) async fn prefetch_new_mail(
    store: &Store,
    scheduler: &AccountScheduler,
    account: &Account,
    session: &mut ProviderSession,
    ctx: &OperationContext,
    mails: &[NewMailSummary],
) {
    // Every surface — including the background worker — loads the persisted
    // config through `api::init`, so the toggle is read from global state.
    // The fallback only covers a state that should never be missing here.
    let enabled = lock_state()
        .as_ref()
        .is_none_or(|state| state.config_doc.settings.prefetch_bodies);
    if !enabled || mails.is_empty() {
        return;
    }
    // Cap actual downloads, not summaries: a skipped summary (cached,
    // oversized, moved) must not consume one of the ten attempts.
    let mut fetched = 0;
    for mail in mails.iter() {
        if fetched >= NEW_MAIL_PREFETCH_LIMIT {
            break;
        }
        // Revalidate against the store: the message may have been moved,
        // trashed, or already opened (and thus cached) while the pass ran.
        let Ok(Some(stored)) = store.message(&mail.message_id) else {
            continue;
        };
        if stored.header.size > MAX_BODY_BYTES {
            continue;
        }
        let Ok(memberships) = store.message_memberships(&mail.message_id) else {
            continue;
        };
        if !memberships.contains(&mail.folder_id) {
            continue;
        }
        match store.body(&mail.message_id) {
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(error) => {
                log::warn!("new-mail prefetch cache check: {error}");
                continue;
            }
        }
        if store.body_state(&mail.message_id).ok().flatten().as_deref() == Some("none") {
            continue;
        }
        // A message with no provider identity cannot be prefetched.
        let Ok(remote) = store.remote_message(&account.id, &mail.message_id) else {
            continue;
        };
        // Reborrow: the `&mut` must survive across loop iterations.
        fetched += 1;
        let operation = async { body::fetch_body_with(&mut *session, ctx, &remote).await };
        let content = match scheduler.run_background(ctx, operation).await {
            Ok(Some(Ok(content))) => content,
            Ok(Some(Err(error))) => {
                log::warn!("new-mail prefetch {}: {error}", mail.message_id);
                continue;
            }
            // Busy gate: the user is interacting; stop this pass's batch.
            Ok(None) => break,
            Err(error) => {
                log::debug!("new-mail prefetch deferred: {}", scheduler_message(error));
                break;
            }
        };
        body::cache_body_content(store, &mail.message_id, &content);
    }
}

pub(super) fn prefetch_candidate_is_current(
    state: &AppState,
    candidate: &PrefetchCandidate,
) -> bool {
    state
        .config_doc
        .accounts
        .iter()
        .any(|a| a.id == candidate.account_id)
        && state
            .store
            .message(&candidate.message_id)
            .ok()
            .flatten()
            .is_some_and(|m| {
                let in_folder = state
                    .store
                    .message_memberships(&m.id)
                    .map(|memberships| memberships.contains(&candidate.folder_id))
                    .unwrap_or(false);
                let same_remote = state
                    .store
                    .remote_message(&candidate.account_id, &m.id)
                    .is_ok_and(|remote| remote == candidate.remote);
                m.account_id == candidate.account_id
                    && in_folder
                    && same_remote
                    && m.header.size <= MAX_BODY_BYTES
            })
}

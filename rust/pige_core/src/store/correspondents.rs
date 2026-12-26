//! Replay-safe correspondent evidence and the aggregated suggestion projection.
//!
//! Every native message or accepted operation is recorded once as
//! `correspondence_evidence`, with `(address, role)` rows underneath it. The
//! `contact_addresses` projection is always recomputed from those role rows, so
//! suggestions never depend on an increment that a replayed page could repeat.
//!
//! Evidence is intentionally not tied to `messages` by a foreign key: deleting
//! a remote message, evicting cache content, or clearing a folder must leave the
//! learned correspondent intact. Only deleting the account cascades it away.

use std::collections::HashSet;

use rusqlite::{OptionalExtension, StatementStatus, params, params_from_iter};

use crate::account::AccountId;
use crate::contacts::learn;
use crate::contacts::normalize::normalize_address;
use crate::contacts::rank::{
    RecipientCandidate, recipient_account_search_sql, recipient_account_token_search_sql,
};
use crate::contacts::types::{
    AddressKey, EvidenceId, HeaderRole, LearningOrigin, Observation, ObservationTrust,
};
use crate::mail::{Address, MessageId};
use crate::providers::{HistoryPage, OperationContext, ProviderCursor};

use super::jobs::{check_checkpoint_in, check_generation_in, set_checkpoint_in};
use super::messages::cached_messages_after_on;
use super::{Store, StoreError};

impl Store {
    /// Persist one piece of correspondence evidence and its normalized
    /// observations atomically.
    ///
    /// `evidence` is the caller's stable native identity (provider message id,
    /// outbox operation id, or local cache id). Repeating the same identity is
    /// idempotent. Invalid addresses are skipped without failing the write.
    ///
    /// `fingerprint` is the optional normalized header hint (see
    /// [`crate::contacts::learn::header_fingerprint`]) that lets a different
    /// native id for the same logical message converge on existing evidence.
    /// Passing `None` keeps dedup to the native identity alone.
    pub fn record_observations(
        &self,
        ctx: &OperationContext,
        evidence: &EvidenceId,
        origin: LearningOrigin,
        fingerprint: Option<&str>,
        observations: &[Observation],
    ) -> Result<(), StoreError> {
        let conn = self.connection();
        let tx = conn.unchecked_transaction()?;
        check_generation_in(&tx, &ctx.account, ctx.generation)?;
        record_observations_in(
            &tx,
            &ctx.account,
            evidence,
            origin,
            fingerprint,
            observations,
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Record one deliberate recipient choice made in compose.
    ///
    /// This is deliberately a stable evidence id per address: repeated picks
    /// refresh `last_seen` but cannot inflate frequency, while arbitrary typing
    /// never reaches this method. The user-authored display name (if any) is
    /// learned as deliberate evidence.
    pub fn record_selection(
        &self,
        ctx: &OperationContext,
        address: &Address,
    ) -> Result<(), StoreError> {
        let key = normalize_address(address)
            .map_err(|error| StoreError::corrupt("contacts.address", error.to_string()))?;
        let observation = Observation {
            key: key.clone(),
            address: address.clone(),
            role: HeaderRole::To,
            last_seen: now_unix(),
            outgoing: true,
            trust: ObservationTrust::Deliberate,
        };
        let evidence = EvidenceId(format!("selection:{}", key.0));
        self.record_observations(
            ctx,
            &evidence,
            LearningOrigin::Selection,
            None,
            &[observation],
        )
    }

    /// Persist a history page's observations and advance the history checkpoint
    /// in one transaction. History messages are learned, not inserted into the
    /// visible cache.
    ///
    /// `expected_previous` is the checkpoint the page was produced against (the
    /// same cursor the caller last read). The write is a compare-and-set: a
    /// replayed or out-of-order older page whose expected cursor no longer
    /// matches the durable checkpoint is rejected with [`StoreError::StalePage`]
    /// and neither its observations nor its checkpoint are applied. Pass `None`
    /// for the very first page.
    ///
    /// This convenience form stamps the page with the *current* learning epoch.
    /// A crawl that fetched its page before a clear/rebuild/pause must call
    /// [`Self::apply_history_page_at_epoch`] with the epoch it captured instead.
    pub fn apply_history_page(
        &self,
        ctx: &OperationContext,
        expected_previous: Option<&ProviderCursor>,
        page: &HistoryPage,
    ) -> Result<(), StoreError> {
        let epoch = self.learning_epoch(&ctx.account)?;
        self.apply_history_page_at_epoch(ctx, epoch, expected_previous, page)
    }

    /// Learn up to `limit` already-cached messages that have not yet been
    /// backfilled, then durably advance the local cursor.
    ///
    /// The cursor is a `messages.id` stored in `contact_learning_state`, so a
    /// crash before commit replays the same batch and a restart resumes after
    /// the last committed row. `ExistingCache` reads cached headers only, so it
    /// learns From/To/Cc; `Reply-To` and `Bcc` are not persisted by F5 and are
    /// deliberately excluded here (provider history/live sync still see them).
    ///
    /// Clear disables this path until an explicit rebuild, and pause stops it.
    /// A backfill that captured an older epoch must use
    /// [`Self::learn_existing_cache_page_at_epoch`].
    pub fn learn_existing_cache_page(
        &self,
        ctx: &OperationContext,
        limit: u32,
    ) -> Result<ExistingCachePage, StoreError> {
        let epoch = self.learning_epoch(&ctx.account)?;
        self.learn_existing_cache_page_at_epoch(ctx, limit, epoch)
    }

    /// Epoch-fenced form of [`Self::learn_existing_cache_page`].
    pub fn learn_existing_cache_page_at_epoch(
        &self,
        ctx: &OperationContext,
        limit: u32,
        expected_epoch: u64,
    ) -> Result<ExistingCachePage, StoreError> {
        let limit = limit.max(1);
        let conn = self.connection();
        let tx = conn.unchecked_transaction()?;
        check_generation_in(&tx, &ctx.account, ctx.generation)?;
        let state = learning_state_in(&tx, &ctx.account)?;
        check_learning_write_in(&state, expected_epoch)?;
        if state.cache_backfill_disabled {
            return Err(StoreError::LearningDisabled);
        }

        let after = state.existing_cache_cursor.clone();
        let mut messages =
            cached_messages_after_on(&tx, &ctx.account, after.as_ref(), limit.saturating_add(1))?;
        let has_more = messages.len() > limit as usize;
        messages.truncate(limit as usize);

        for message in &messages {
            let observations =
                learn::observe_cached_message(&ctx.account, &message.header, message.flags.draft);
            let fingerprint = learn::header_fingerprint(&message.header);
            let evidence = EvidenceId::for_local(&message.id);
            record_observations_in(
                &tx,
                &ctx.account,
                &evidence,
                LearningOrigin::ExistingCache,
                Some(&fingerprint),
                &observations,
            )?;
        }

        let next_cursor = messages
            .last()
            .map(|message| message.id.0.clone())
            .or_else(|| state.existing_cache_cursor.map(|cursor| cursor.0));
        tx.execute(
            "INSERT INTO contact_learning_state (account_id, existing_cache_cursor, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(account_id) DO UPDATE SET
                 existing_cache_cursor = excluded.existing_cache_cursor,
                 updated_at = excluded.updated_at",
            params![ctx.account.0, next_cursor, now_unix()],
        )?;
        tx.commit()?;

        Ok(ExistingCachePage {
            scanned: messages.len() as u32,
            has_more,
        })
    }

    /// Current learning epoch for one account. Bumped by clear, rebuild, and
    /// pause/resume so a crawl that started earlier cannot commit.
    pub fn learning_epoch(&self, account: &AccountId) -> Result<u64, StoreError> {
        Ok(self.learning_state(account)?.epoch)
    }

    /// Pause or resume all learning ingestion for one account.
    ///
    /// Pausing keeps every existing suggestion and leaves the history
    /// checkpoint in place so a resume continues where it stopped. Both edges
    /// advance the learning epoch: a page that was already in flight must not
    /// commit while paused, nor immediately after a resume.
    pub fn pause_learning(&self, account: &AccountId, paused: bool) -> Result<(), StoreError> {
        let conn = self.connection();
        let tx = conn.unchecked_transaction()?;
        ensure_learning_state_in(&tx, account)?;
        tx.execute(
            "UPDATE contact_learning_state
             SET learning_paused = ?2,
                 learning_epoch = learning_epoch + 1,
                 updated_at = ?3
             WHERE account_id = ?1",
            params![account.0, bool_int(paused), now_unix()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Remove this account's learned evidence/projection/selections and disable
    /// automatic history and cached-header ingestion.
    ///
    /// Synced contacts and their independently derived suggestions are kept. On
    /// disk this is a logical deletion of the account's learning rows; it is not
    /// a secure forensic erase of SQLite pages.
    pub fn clear_learned_recipients(&self, account: &AccountId) -> Result<(), StoreError> {
        self.reset_learning_in(account, false)
    }

    /// Clear learned data and re-enable automatic history under a new epoch.
    ///
    /// A rebuild is deliberately a fresh learning epoch: it discards what was
    /// learned before and lets a new full-history crawl start from the
    /// beginning. The persistent pause switch is left exactly as the user set
    /// it, and synced contacts are preserved.
    pub fn rebuild_learned_recipients(&self, account: &AccountId) -> Result<(), StoreError> {
        self.reset_learning_in(account, true)
    }

    fn reset_learning_in(
        &self,
        account: &AccountId,
        enable_automatic_learning: bool,
    ) -> Result<(), StoreError> {
        let conn = self.connection();
        let tx = conn.unchecked_transaction()?;
        ensure_learning_state_in(&tx, account)?;

        // Deletes evidence rows (and `evidence_addresses` through its foreign
        // key) and the aggregated learned projection. Selections are ordinary
        // evidence rows with origin `selection`, so they disappear too.
        tx.execute(
            "DELETE FROM correspondence_evidence WHERE account_id = ?1",
            [&account.0],
        )?;
        tx.execute(
            "DELETE FROM contact_addresses WHERE account_id = ?1",
            [&account.0],
        )?;
        // Rebuild the derived projection so the account's synced contacts remain
        // suggestible even though every learned signal for it is gone. Only this
        // account's projection rows are touched; another account's learned
        // suggestions are completely independent of this clear.
        rebuild_recipient_index_for_account_in(&tx, account)?;

        let disabled = if enable_automatic_learning { 0 } else { 1 };
        tx.execute(
            "UPDATE contact_learning_state
             SET existing_cache_cursor = NULL,
                 updated_at = ?2,
                 history_scanned = 0,
                 history_total_hint = NULL,
                 history_complete = 0,
                 history_paused = 0,
                 history_retry_after = 0,
                 learning_epoch = learning_epoch + 1,
                 history_disabled = ?3,
                 cache_backfill_disabled = ?4
             WHERE account_id = ?1",
            params![account.0, now_unix(), disabled, disabled],
        )?;

        // The history checkpoint is not learning evidence, but deleting it
        // makes a new epoch start a full crawl instead of resuming a cursor that
        // may already be past everything the user asked to forget.
        let job_key = serde_json::to_string(&history_job(account))?;
        tx.execute("DELETE FROM job_checkpoints WHERE job_key = ?1", [job_key])?;

        tx.commit()?;
        Ok(())
    }

    /// Epoch-fenced form of [`Self::apply_history_page`]. A page that was
    /// produced before clear/rebuild/pause is rejected instead of committing.
    pub fn apply_history_page_at_epoch(
        &self,
        ctx: &OperationContext,
        expected_epoch: u64,
        expected_previous: Option<&ProviderCursor>,
        page: &HistoryPage,
    ) -> Result<(), StoreError> {
        let conn = self.connection();
        let tx = conn.unchecked_transaction()?;
        check_generation_in(&tx, &ctx.account, ctx.generation)?;
        let state = learning_state_in(&tx, &ctx.account)?;
        check_learning_write_in(&state, expected_epoch)?;
        if state.history_disabled {
            return Err(StoreError::LearningDisabled);
        }
        let key = history_job(&ctx.account);
        check_checkpoint_in(&tx, &key, expected_previous)?;

        // Recompute each affected address once *after* the whole page's
        // evidence is inserted. Recomputing inside the per-message loop makes a
        // page quadratic in the number of accumulated observations, which a
        // full-history crawl would feel as steadily slower pages.
        let mut affected = HashSet::new();
        for message in &page.messages {
            let observations =
                learn::observe_message(&ctx.account, message, LearningOrigin::History);
            let fingerprint = learn::header_fingerprint(&message.header);
            let evidence = EvidenceId::for_message(&message.remote_id);
            affected.extend(record_observations_collect_in(
                &tx,
                &ctx.account,
                &evidence,
                LearningOrigin::History,
                Some(&fingerprint),
                &observations,
            )?);
        }
        for key in affected {
            recompute_contact_address_in(&tx, &ctx.account, &key)?;
        }

        // The history job checkpoint (above, via `job_checkpoints`) is the single
        // durable history cursor. `contact_learning_state` only tracks the local
        // ExistingCache backfill; there is no second, unread history copy.
        set_checkpoint_in(&tx, &key, ctx.generation, &page.checkpoint)?;
        tx.commit()?;
        Ok(())
    }

    /// Restart-safe local learning progress for one account.
    pub fn learning_state(&self, account: &AccountId) -> Result<LearningState, StoreError> {
        learning_state_in(&self.connection(), account)
    }

    /// Durable header-history progress for one account, without network work.
    pub fn history_state(&self, account: &AccountId) -> Result<HistoryState, StoreError> {
        let row: Option<(i64, Option<i64>, i64, i64, i64)> = self
            .connection()
            .query_row(
                "SELECT history_scanned, history_total_hint, history_complete,
                        history_paused, history_retry_after
                 FROM contact_learning_state WHERE account_id = ?1",
                [&account.0],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        Ok(match row {
            Some((scanned, total_hint, complete, paused, retry_after)) => HistoryState {
                progress: HistoryProgress {
                    scanned: scanned.max(0) as u64,
                    total_hint: total_hint.map(|value| value.max(0) as u64),
                    complete: complete != 0,
                    paused: paused != 0,
                },
                retry_after_ms: retry_after,
            },
            None => HistoryState::default(),
        })
    }

    /// Persist one slice's progress under the account's generation fence.
    /// Progress is monotonic: `scanned` never decreases, and once a crawl is
    /// complete a late tail write cannot transiently mark it incomplete again.
    /// A history retry delay is independent of this write and is preserved.
    ///
    /// This convenience form stamps the write with the *current* learning epoch.
    /// A crawl that captured its epoch before fetching a page must call
    /// [`Self::record_history_progress_at_epoch`] instead, otherwise a page from
    /// before a clear/rebuild could still mark the new epoch complete.
    pub fn record_history_progress(
        &self,
        ctx: &OperationContext,
        progress: HistoryProgress,
    ) -> Result<(), StoreError> {
        let epoch = self.learning_epoch(&ctx.account)?;
        self.record_history_progress_at_epoch(ctx, epoch, progress)
    }

    /// Epoch-fenced form of [`Self::record_history_progress`]. Progress produced
    /// under an older learning epoch is rejected with
    /// [`StoreError::StaleLearningEpoch`] instead of completing or rewinding the
    /// new epoch that clear/rebuild/pause just started.
    pub fn record_history_progress_at_epoch(
        &self,
        ctx: &OperationContext,
        expected_epoch: u64,
        progress: HistoryProgress,
    ) -> Result<(), StoreError> {
        let conn = self.connection();
        let tx = conn.unchecked_transaction()?;
        check_generation_in(&tx, &ctx.account, ctx.generation)?;
        let state = learning_state_in(&tx, &ctx.account)?;
        check_learning_write_in(&state, expected_epoch)?;
        if state.history_disabled {
            return Err(StoreError::LearningDisabled);
        }
        tx.execute(
            "INSERT INTO contact_learning_state
                 (account_id, existing_cache_cursor, updated_at, history_scanned,
                  history_total_hint, history_complete, history_paused)
             VALUES (?1, NULL, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(account_id) DO UPDATE SET
                 updated_at = excluded.updated_at,
                 history_scanned = MAX(contact_learning_state.history_scanned,
                                       excluded.history_scanned),
                 history_total_hint = COALESCE(excluded.history_total_hint,
                                               contact_learning_state.history_total_hint),
                 -- A late tail write (budget/gate exit) must never undo a
                 -- concurrent completion. Completion is monotonic until the
                 -- learning row itself is cleared.
                 history_complete = CASE
                     WHEN contact_learning_state.history_complete <> 0 THEN 1
                     ELSE excluded.history_complete
                 END,
                 history_paused = CASE
                     WHEN contact_learning_state.history_complete <> 0 THEN 0
                     ELSE excluded.history_paused
                 END",
            params![
                ctx.account.0,
                now_unix(),
                progress.scanned.min(i64::MAX as u64) as i64,
                progress
                    .total_hint
                    .map(|value| value.min(i64::MAX as u64) as i64),
                bool_int(progress.complete),
                bool_int(progress.paused),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Persist a rate-limit delay so a restart does not immediately retry.
    ///
    /// This convenience form stamps the write with the *current* learning epoch;
    /// a crawl must use [`Self::record_history_retry_after_at_epoch`] with the
    /// epoch it captured before the request.
    pub fn record_history_retry_after(
        &self,
        ctx: &OperationContext,
        until_ms: i64,
    ) -> Result<(), StoreError> {
        let epoch = self.learning_epoch(&ctx.account)?;
        self.record_history_retry_after_at_epoch(ctx, epoch, until_ms)
    }

    /// Epoch-fenced form of [`Self::record_history_retry_after`]. A delay
    /// produced under an older epoch must not delay the crawl that a rebuild
    /// just restarted.
    pub fn record_history_retry_after_at_epoch(
        &self,
        ctx: &OperationContext,
        expected_epoch: u64,
        until_ms: i64,
    ) -> Result<(), StoreError> {
        let conn = self.connection();
        let tx = conn.unchecked_transaction()?;
        check_generation_in(&tx, &ctx.account, ctx.generation)?;
        let state = learning_state_in(&tx, &ctx.account)?;
        check_learning_write_in(&state, expected_epoch)?;
        if state.history_disabled {
            return Err(StoreError::LearningDisabled);
        }
        tx.execute(
            "INSERT INTO contact_learning_state
                 (account_id, existing_cache_cursor, updated_at, history_retry_after)
             VALUES (?1, NULL, ?2, ?3)
             ON CONFLICT(account_id) DO UPDATE SET
                 updated_at = excluded.updated_at,
                 history_retry_after = excluded.history_retry_after",
            params![ctx.account.0, now_unix(), until_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Clear any pending rate-limit delay.
    pub fn clear_history_retry_after(&self, ctx: &OperationContext) -> Result<(), StoreError> {
        let conn = self.connection();
        let tx = conn.unchecked_transaction()?;
        check_generation_in(&tx, &ctx.account, ctx.generation)?;
        tx.execute(
            "UPDATE contact_learning_state
             SET history_retry_after = 0, updated_at = ?2
             WHERE account_id = ?1",
            params![ctx.account.0, now_unix()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// All aggregated correspondent suggestions for one account, newest first.
    pub fn learned_addresses(
        &self,
        account: &AccountId,
    ) -> Result<Vec<LearnedAddress>, StoreError> {
        let conn = self.connection();
        let mut statement = conn.prepare(
            "SELECT address_key, email, display_name, trust, outgoing, last_seen, evidence_count
             FROM contact_addresses
             WHERE account_id = ?1
             ORDER BY last_seen DESC, evidence_count DESC, address_key",
        )?;
        let mut rows = statement.query([&account.0])?;
        let mut learned = Vec::new();
        while let Some(row) = rows.next()? {
            learned.push(learned_from_row(row)?);
        }
        Ok(learned)
    }

    /// One aggregated correspondent, keyed by its normalized address.
    pub fn learned_address(
        &self,
        account: &AccountId,
        key: &AddressKey,
    ) -> Result<Option<LearnedAddress>, StoreError> {
        let conn = self.connection();
        let mut statement = conn.prepare(
            "SELECT address_key, email, display_name, trust, outgoing, last_seen, evidence_count
             FROM contact_addresses
             WHERE account_id = ?1 AND address_key = ?2",
        )?;
        let mut rows = statement.query(params![account.0, key.0])?;
        match rows.next()? {
            Some(row) => Ok(Some(learned_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// The distinct header roles evidence has recorded for one address.
    pub fn learned_roles(
        &self,
        account: &AccountId,
        key: &AddressKey,
    ) -> Result<Vec<HeaderRole>, StoreError> {
        let conn = self.connection();
        let mut statement = conn.prepare(
            "SELECT DISTINCT role FROM evidence_addresses
             WHERE account_id = ?1 AND address_key = ?2
             ORDER BY CASE role
                 WHEN 'from' THEN 0
                 WHEN 'reply_to' THEN 1
                 WHEN 'to' THEN 2
                 WHEN 'cc' THEN 3
                 WHEN 'bcc' THEN 4
                 ELSE 5 END",
        )?;
        let mut rows = statement.query(params![account.0, key.0])?;
        let mut roles = Vec::new();
        while let Some(row) = rows.next()? {
            let role: String = row.get(0)?;
            if let Some(role) = HeaderRole::from_db(&role) {
                roles.push(role);
            }
        }
        Ok(roles)
    }

    /// Search the indexed recipient projection for every account.
    ///
    /// Each account contributes two independently capped pages: exact
    /// folded-name/address matches and the remaining prefix matches. Both are
    /// driven by `recipient_index_account_rank`, so a broad prefix stops after
    /// `cap` rows instead of materializing and sorting the whole token range.
    /// Within one account the query-dependent exact/current tie-breakers are
    /// constant, so the union of the per-account pages is a superset of the true
    /// global top candidates; the caller applies the final deterministic order.
    /// No evidence rows are touched.
    pub fn recipient_candidates(
        &self,
        sending_account: &AccountId,
        folded_query: &str,
        tokens: &[String],
        cap: usize,
    ) -> Result<Vec<RecipientCandidate>, StoreError> {
        Ok(self
            .recipient_candidates_with_steps(sending_account, folded_query, tokens, cap)?
            .0)
    }

    /// SQLite VM steps consumed by the candidate lookup. Test-only hook used by
    /// the 100k-address fixture to prove a short prefix is bounded work.
    #[doc(hidden)]
    pub fn recipient_search_vm_steps(
        &self,
        sending_account: &AccountId,
        folded_query: &str,
        tokens: &[String],
        cap: usize,
    ) -> Result<i64, StoreError> {
        Ok(self
            .recipient_candidates_with_steps(sending_account, folded_query, tokens, cap)?
            .1)
    }

    fn recipient_candidates_with_steps(
        &self,
        _sending_account: &AccountId,
        folded_query: &str,
        tokens: &[String],
        cap: usize,
    ) -> Result<(Vec<RecipientCandidate>, i64), StoreError> {
        if tokens.is_empty() || cap == 0 {
            return Ok((Vec::new(), 0));
        }
        let conn = self.connection();
        let accounts = store_account_ids(&conn)?;

        let mut candidates = Vec::new();
        let mut steps = 0i64;
        for account in accounts {
            for exact in [true, false] {
                let sql = if exact {
                    recipient_account_search_sql(tokens.len(), true)
                } else {
                    let (drive, probe_steps) = choose_prefix_drive(&conn, &account, tokens)?;
                    steps += probe_steps;
                    match drive {
                        PrefixDrive::NoMatches => continue,
                        PrefixDrive::Token(driving) => {
                            recipient_account_token_search_sql(tokens.len(), driving)
                        }
                        PrefixDrive::Rank => recipient_account_search_sql(tokens.len(), false),
                    }
                };
                let values = recipient_query_values(&account, folded_query, tokens, cap);
                let mut statement = conn.prepare(&sql)?;
                {
                    let mut rows = statement.query(params_from_iter(values))?;
                    while let Some(row) = rows.next()? {
                        candidates.push(candidate_from_row(row)?);
                    }
                }
                steps += i64::from(statement.get_status(StatementStatus::VmStep));
            }
        }
        Ok((candidates, steps))
    }

    /// `EXPLAIN QUERY PLAN` for the real recipient lookup. Exposed for the
    /// 100k-address fixture test; it uses exactly the production SQL and values.
    #[doc(hidden)]
    pub fn explain_recipient_search(
        &self,
        _sending_account: &AccountId,
        folded_query: &str,
        tokens: &[String],
        cap: usize,
    ) -> Result<Vec<String>, StoreError> {
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.connection();
        let mut plan = Vec::new();
        for account in store_account_ids(&conn)? {
            for exact in [true, false] {
                let label = if exact { "exact" } else { "prefix" };
                let sql = if exact {
                    recipient_account_search_sql(tokens.len(), true)
                } else {
                    match choose_prefix_drive(&conn, &account, tokens)?.0 {
                        PrefixDrive::NoMatches => continue,
                        PrefixDrive::Token(driving) => {
                            recipient_account_token_search_sql(tokens.len(), driving)
                        }
                        PrefixDrive::Rank => recipient_account_search_sql(tokens.len(), false),
                    }
                };
                let sql = format!("EXPLAIN QUERY PLAN {sql}");
                let values = recipient_query_values(&account, folded_query, tokens, cap);
                let mut statement = conn.prepare(&sql)?;
                let mut rows = statement.query(params_from_iter(values))?;
                while let Some(row) = rows.next()? {
                    plan.push(format!("{account} {label}: {}", row.get::<_, String>(3)?));
                }
            }
        }
        Ok(plan)
    }

    /// Rebuild both derived recipient tables from their durable sources. Used
    /// after migration and by repair tooling; ordinary writes refresh only the
    /// affected address key.
    pub fn rebuild_recipient_index(&self) -> Result<(), StoreError> {
        let conn = self.connection();
        let tx = conn.unchecked_transaction()?;
        rebuild_recipient_index_in(&tx)?;
        tx.commit()?;
        Ok(())
    }
}

fn learned_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LearnedAddress> {
    let key: String = row.get(0)?;
    let email: String = row.get(1)?;
    let display_name: Option<String> = row.get(2)?;
    let trust: String = row.get(3)?;
    let outgoing: i64 = row.get(4)?;
    let last_seen: i64 = row.get(5)?;
    let evidence_count: i64 = row.get(6)?;
    Ok(LearnedAddress {
        key: AddressKey(key),
        address: Address::new(display_name, email),
        evidence_count: evidence_count.max(0) as u32,
        outgoing: outgoing != 0,
        trust: ObservationTrust::from_db(&trust).unwrap_or(ObservationTrust::Ordinary),
        last_seen,
    })
}

/// Make sure an account has a durable learning-controls row without changing
/// any existing value.
fn ensure_learning_state_in(
    conn: &rusqlite::Connection,
    account: &AccountId,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT OR IGNORE INTO contact_learning_state (account_id, updated_at)
         VALUES (?1, 0)",
        [&account.0],
    )?;
    Ok(())
}

fn learning_state_in(
    conn: &rusqlite::Connection,
    account: &AccountId,
) -> Result<LearningState, StoreError> {
    let row: Option<(Option<String>, i64, i64, i64, i64, i64)> = conn
        .query_row(
            "SELECT existing_cache_cursor, updated_at, learning_epoch, learning_paused,
                    history_disabled, cache_backfill_disabled
             FROM contact_learning_state WHERE account_id = ?1",
            [&account.0],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    Ok(match row {
        Some((cursor, updated_at, epoch, paused, history_disabled, cache_disabled)) => {
            LearningState {
                existing_cache_cursor: cursor.map(MessageId),
                updated_at,
                epoch: epoch.max(0) as u64,
                paused: paused != 0,
                history_disabled: history_disabled != 0,
                cache_backfill_disabled: cache_disabled != 0,
            }
        }
        None => LearningState::default(),
    })
}

/// Reject a page that was produced before the account's learning controls last
/// moved. Clear/rebuild also set the source-specific disabled flags, which the
/// caller checks separately.
fn check_learning_write_in(state: &LearningState, expected_epoch: u64) -> Result<(), StoreError> {
    if state.epoch != expected_epoch {
        return Err(StoreError::StaleLearningEpoch {
            expected: expected_epoch,
            actual: state.epoch,
        });
    }
    if state.paused {
        return Err(StoreError::LearningPaused);
    }
    Ok(())
}

fn bool_int(value: bool) -> i64 {
    if value { 1 } else { 0 }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

mod index;
mod observations;
mod query;
mod types;
pub(crate) use index::*;
pub(crate) use observations::*;
pub(crate) use query::*;
pub use types::*;

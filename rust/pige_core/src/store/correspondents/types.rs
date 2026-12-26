//! Learned-address, learning-state and history types.

use crate::account::AccountId;
use crate::contacts::types::{AddressKey, ObservationTrust};
use crate::mail::{Address, MessageId};
use crate::providers::{JobKey, JobKind};

/// The durable history job's source. History paging is account-wide, like sync.
pub const HISTORY_SOURCE: &str = "account";

/// The durable key for an account's header-history crawl.
pub fn history_job(account: &AccountId) -> JobKey {
    JobKey {
        account: account.clone(),
        kind: JobKind::History,
        source: HISTORY_SOURCE.to_string(),
    }
}

/// One aggregated suggestion, derived from evidence rather than a counter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearnedAddress {
    pub key: AddressKey,
    pub address: Address,
    /// Number of distinct pieces of evidence that mentioned this address.
    pub evidence_count: u32,
    pub outgoing: bool,
    pub trust: ObservationTrust,
    pub last_seen: i64,
}

/// Restart-safe progress of local learning work for one account.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LearningState {
    /// Last cached `messages.id` learned by the ExistingCache backfill.
    pub existing_cache_cursor: Option<MessageId>,
    pub updated_at: i64,
    /// Monotonic fence for crawl pages. Clear, rebuild, pause, and resume bump
    /// it so a page produced under an older epoch cannot commit.
    pub epoch: u64,
    /// The user's persistent pause switch. Existing suggestions are untouched.
    pub paused: bool,
    /// Clear disabled the provider history crawl until an explicit rebuild.
    pub history_disabled: bool,
    /// Clear disabled the local ExistingCache backfill until an explicit rebuild.
    pub cache_backfill_disabled: bool,
}

/// Restart-safe progress of the provider header-history crawl.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HistoryProgress {
    pub scanned: u64,
    pub total_hint: Option<u64>,
    pub complete: bool,
    pub paused: bool,
}

/// Durable history progress plus any pending rate-limit delay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HistoryState {
    pub progress: HistoryProgress,
    /// Epoch milliseconds before which no provider request may be made.
    pub retry_after_ms: i64,
}

/// Result of one bounded ExistingCache backfill page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExistingCachePage {
    pub scanned: u32,
    pub has_more: bool,
}

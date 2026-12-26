//! Account lifecycle: guarded backend switching, the interactive-auth
//! wrappers, new-account commits, and crash recovery.
//!
//! The configuration document remains the source of truth for accounts, and
//! protected credentials remain in the platform credential store. A backend
//! switch therefore spans two durable stores. To make that pair recoverable, the
//! switch writes a **non-secret** [`SwitchIntent`] first, then:
//!
//! 1. copies the previous active credential to a lifecycle reference,
//! 2. records that the backup is confirmed (`BackedUp`),
//! 3. writes the new active credential and only then records `CredentialWritten`,
//! 4. publishes the new configuration and only then records `ConfigWritten`,
//! 5. clears only provider-derived cache/checkpoints (`Completed`), and
//! 6. removes the intent before discarding its temporary references.
//!
//! A crash before the target configuration is confirmed is rolled back at
//! startup; a crash after it completes forward, except for session-only
//! credentials (which cannot survive a restart) where the old backend and
//! credential are restored. The phase is a record of what was *confirmed*, never
//! of what was about to be attempted, so a phase at or above `CredentialWritten`
//! is the only evidence that the new credential is active.

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use crate::account::AccountId;
use crate::providers::ProviderError;
use crate::store::StoreError;

use super::{lock_state, not_initialized_message};

/// How long a lifecycle reference (rollback backup) is retained. It is removed
/// as soon as the switch completes; the constant only bounds a crashed writer.
const LIFECYCLE_REFERENCE_TTL: Duration = Duration::from_secs(30);

/// Confirmed switch progression. Every value is written only *after* the step it
/// names returned success. Recovery branches on these confirmations, never on
/// "the write was about to be attempted".
pub(crate) const PHASE_INTENT: u8 = 0;
/// The previous credential (when present) is copied to the rollback reference.
pub(crate) const PHASE_BACKED_UP: u8 = 1;
/// The new active credential write returned success.
pub(crate) const PHASE_CREDENTIAL_WRITTEN: u8 = 2;
/// The target account configuration was saved and mirrored.
pub(crate) const PHASE_CONFIG_WRITTEN: u8 = 3;
/// The provider cache/checkpoints were cleared; only reference cleanup remains.
pub(crate) const PHASE_COMPLETED: u8 = 4;

/// Test-only crash points. `1` simulates a process death immediately after the
/// new secret was activated; `2` immediately after the configuration was
/// published. Production never sets this.
static SWITCH_CRASH_POINT: AtomicU8 = AtomicU8::new(0);

#[doc(hidden)]
pub fn inject_switch_crash_after_secret() {
    SWITCH_CRASH_POINT.store(1, Ordering::SeqCst);
}

#[doc(hidden)]
pub fn inject_switch_crash_after_config() {
    SWITCH_CRASH_POINT.store(2, Ordering::SeqCst);
}

#[doc(hidden)]
pub fn clear_switch_crash() {
    SWITCH_CRASH_POINT.store(0, Ordering::SeqCst);
}

fn simulated_crash(point: u8) -> Result<(), String> {
    if SWITCH_CRASH_POINT.load(Ordering::SeqCst) == point {
        Err("simulated backend switch crash".to_string())
    } else {
        Ok(())
    }
}

fn map_store(error: StoreError) -> String {
    format!("account lifecycle: {error}")
}

fn map_secret(error: ProviderError) -> String {
    format!("account credential: {}", error.safe_message)
}

fn switch_block_message(blockers: &[String]) -> String {
    format!(
        "Resolve {} pending or uncertain submission(s) before switching this account's backend",
        blockers.len()
    )
}

/// Refuse a backend switch while any submission for the account is not final.
///
/// `queued`, `preparing`, `submitting`, an accepted-but-unfinalized Sent copy,
/// and `uncertain` all block. Legacy `sending`/`failed` rows decode to
/// `uncertain`; `sent_local` decodes to `accepted`. A draft, a completed
/// delivery, or an evidenced rejection does not block.
pub fn can_switch_backend(account: &AccountId) -> Result<(), String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| not_initialized_message().to_string())?;
    state
        .config_doc
        .accounts
        .iter()
        .find(|candidate| &candidate.id == account)
        .ok_or_else(|| format!("unknown account {account}"))?;
    if state.store.has_switch_intent(account).map_err(map_store)? {
        return Err("a backend switch for this account is already in progress".to_string());
    }
    let blockers = state
        .store
        .outbox_switch_blockers(account)
        .map_err(map_store)?;
    if !blockers.is_empty() {
        return Err(switch_block_message(&blockers));
    }
    Ok(())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

mod auth;
mod recovery;
mod switch;
pub use auth::*;
pub(crate) use recovery::*;
pub use switch::*;

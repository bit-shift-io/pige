//! Migration v18: draft tombstones.
//!
//! Discarding a draft deletes the local row immediately and deletes the
//! provider copy as soon as the account is reachable. Between those two
//! moments the pull would re-import the still-existing server copy — the
//! discarded draft resurrects. A tombstone remembers the deleted provider
//! identity per account so the pull skips it, and doubles as the durable
//! delete queue: the sync pass drains tombstones by deleting the server copy,
//! and only then removes the tombstone.
//!
//! The table is created only when absent so replaying the pipeline on an
//! already-upgraded schema is harmless.

use rusqlite::Connection;

use crate::store::StoreError;

pub fn apply(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS draft_tombstones (
             account_id TEXT NOT NULL,
             remote_id  TEXT NOT NULL,
             folder     TEXT NOT NULL,
             deleted_at INTEGER NOT NULL,
             PRIMARY KEY (account_id, remote_id, folder)
         );",
    )?;
    Ok(())
}

//! Migration v17: provider draft identity on the outbox.
//!
//! Two-way draft sync needs every outbox row to remember whether a provider
//! copy of the draft exists, where it lives, and how far the local row has
//! drifted from it. Four nullable columns carry that identity: the provider's
//! own draft id, the folder holding it, the push posture
//! (`pending_push`/`synced`/`dirty`), and the provider-reported modification
//! time used for last-write-wins conflict resolution.
//!
//! Existing rows predate provider drafts, so they decode with no identity at
//! all. Columns are added only when absent so replaying the pipeline on an
//! already-upgraded schema is harmless.

use rusqlite::Connection;

use crate::store::StoreError;

pub fn apply(conn: &Connection) -> Result<(), StoreError> {
    add_column(conn, "draft_remote_id", "TEXT")?;
    add_column(conn, "draft_remote_folder", "TEXT")?;
    add_column(conn, "draft_sync_state", "TEXT")?;
    add_column(conn, "draft_provider_updated_at", "INTEGER")?;
    Ok(())
}

fn add_column(conn: &Connection, column: &str, definition: &str) -> Result<(), StoreError> {
    if !has_column(conn, "outbox", column)? {
        conn.execute_batch(&format!(
            "ALTER TABLE outbox ADD COLUMN {column} {definition};"
        ))?;
    }
    Ok(())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, StoreError> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

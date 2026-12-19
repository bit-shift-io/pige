//! Migration v21: when each folder was last opened, so navigation can show an
//! account's recently used folders and fold the rest away.

use rusqlite::Connection;

use crate::store::StoreError;

pub fn apply(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS folder_usage (
             folder_id TEXT PRIMARY KEY REFERENCES folders(id) ON DELETE CASCADE,
             last_opened INTEGER NOT NULL
         );",
    )?;
    Ok(())
}

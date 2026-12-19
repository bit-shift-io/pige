//! Migration v19: persist `Reply-To`.
//!
//! The header parser already reads `Reply-To`, but the cache dropped it, so a
//! reply to a mailing list or a support desk went to `From` instead of where
//! the sender asked replies to go. Existing rows read back an empty list until
//! the next header sync refreshes them.

use rusqlite::Connection;

use crate::store::StoreError;

pub fn apply(conn: &Connection) -> Result<(), StoreError> {
    let exists: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('messages') WHERE name = 'reply_to_json'")?
        .exists([])?;
    if !exists {
        conn.execute_batch(
            "ALTER TABLE messages ADD COLUMN reply_to_json TEXT NOT NULL DEFAULT '[]';",
        )?;
    }
    Ok(())
}

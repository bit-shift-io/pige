//! Migration v20: an indexed newest-first path for the conversation list.
//!
//! The list used to rank every message in a folder (window functions over the
//! whole folder) on each snapshot. Membership rows now carry a copy of the
//! message date, kept in step by triggers, and `(folder_id, date DESC)` is
//! indexed, so the list can walk a folder newest-first and stop as soon as it
//! has a page of threads.
//!
//! The copy is maintained entirely in SQL: inserting a membership reads the
//! message's date, and changing a message's date updates its memberships, so no
//! write path in Rust has to remember it.

use rusqlite::Connection;

use crate::store::StoreError;

pub fn apply(conn: &Connection) -> Result<(), StoreError> {
    let exists: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('message_collections') WHERE name = 'date'")?
        .exists([])?;
    if !exists {
        conn.execute_batch(
            "ALTER TABLE message_collections ADD COLUMN date INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    conn.execute_batch(
        "UPDATE message_collections
             SET date = COALESCE((SELECT m.date FROM messages m WHERE m.id = message_id), 0);

         CREATE INDEX IF NOT EXISTS message_collections_folder_date
             ON message_collections(folder_id, date DESC);

         CREATE TRIGGER IF NOT EXISTS message_collections_date_insert
         AFTER INSERT ON message_collections
         BEGIN
             UPDATE message_collections
                 SET date = COALESCE((SELECT m.date FROM messages m WHERE m.id = new.message_id), 0)
                 WHERE message_id = new.message_id AND folder_id = new.folder_id;
         END;

         CREATE TRIGGER IF NOT EXISTS message_collections_date_follow
         AFTER UPDATE OF date ON messages
         WHEN old.date IS NOT new.date
         BEGIN
             UPDATE message_collections SET date = new.date WHERE message_id = new.id;
         END;",
    )?;
    Ok(())
}

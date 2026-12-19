//! Scalable snapshot queries: the indexed conversation-list walk must return
//! exactly what the original whole-folder window query returned, contact
//! counts come from one aggregate, and search matches word prefixes.

use pige_core::account::{Account, AccountId, AuthKind, Security, ServerConfig};
use pige_core::mail::{
    Address, Conversation, Flags, Folder, FolderId, FolderKind, MessageHeader, MessageId,
    StoredMessage, ThreadId, Uid,
};
use pige_core::providers::{ContactSourceId, RemoteContactId};
use pige_core::search::SearchScope;
use pige_core::store::Store;
use rusqlite::{Connection, params};
use tempfile::TempDir;

fn account(id: &str) -> Account {
    Account {
        id: AccountId(id.to_string()),
        label: id.to_string(),
        email: format!("{id}@example.com"),
        display_name: id.to_string(),
        backend: pige_core::account::MailBackend::ImapSmtp {
            username: format!("{id}@example.com"),
            imap: ServerConfig {
                host: "imap.example.com".to_string(),
                port: 993,
                security: Security::Tls,
            },
            smtp: ServerConfig {
                host: "smtp.example.com".to_string(),
                port: 465,
                security: Security::Tls,
            },
            auth: AuthKind::Password,
        },
        contact_sources: Vec::new(),
        sort_order: 0,
        color: None,
    }
}

fn folder(id: &str, account: &AccountId, kind: FolderKind) -> Folder {
    Folder {
        id: FolderId(id.to_string()),
        account_id: account.clone(),
        name: id.to_string(),
        delimiter: Some("/".to_string()),
        kind,
        unread: 0,
        total: 0,
        uidvalidity: Some(1),
        uidnext: Some(1),
    }
}

#[allow(clippy::too_many_arguments)]
fn message(
    id: &str,
    account: &AccountId,
    folder: &FolderId,
    uid: u32,
    thread: &str,
    date: i64,
    seen: bool,
    snippet: &str,
    attachments: bool,
) -> StoredMessage {
    StoredMessage {
        id: MessageId(id.to_string()),
        account_id: account.clone(),
        folder_id: Some(folder.clone()),
        uid: Some(Uid(uid)),
        uidvalidity: Some(1),
        header: MessageHeader {
            message_id: Some(format!("<{id}@example.com>")),
            in_reply_to: None,
            references: Vec::new(),
            subject: format!("Subject of {id}"),
            from: vec![Address::new(Some(format!("Sender {id}")), "s@example.com")],
            to: Vec::new(),
            cc: Vec::new(),
            reply_to: Vec::new(),
            bcc: Vec::new(),
            date,
            size: 100,
        },
        flags: Flags {
            seen,
            ..Flags::default()
        },
        thread_id: ThreadId(thread.to_string()),
        snippet: snippet.to_string(),
        has_attachments: attachments,
    }
}

/// The pre-v20 folder query, kept verbatim as the oracle.
fn oracle_folder(
    conn: &Connection,
    folder: &str,
    limit: u32,
    before: Option<i64>,
) -> Vec<(String, String, i64, u32, u32, bool, String)> {
    let mut stmt = conn
        .prepare(
            "WITH scoped AS (
                 SELECT m.rowid AS rowid, m.thread_id AS thread_id, m.account_id AS account_id,
                        m.subject AS subject, m.date AS date,
                        m.has_attachments AS has_attachments, m.flags AS flags
                 FROM messages m
                 JOIN message_collections mc ON mc.message_id = m.id
                 WHERE mc.folder_id = ?1
             ),
             ranked AS (
                 SELECT thread_id, account_id, subject, date,
                     COUNT(*) OVER (PARTITION BY thread_id) AS message_count,
                     SUM(CASE WHEN (flags & 1) = 0 THEN 1 ELSE 0 END)
                         OVER (PARTITION BY thread_id) AS unread,
                     MAX(has_attachments) OVER (PARTITION BY thread_id) AS any_attachments,
                     ROW_NUMBER() OVER (
                         PARTITION BY thread_id ORDER BY date DESC, rowid DESC
                     ) AS rank
                 FROM scoped
             )
             SELECT thread_id, account_id, date, message_count, unread, any_attachments, subject
             FROM ranked
             WHERE rank = 1 AND (?2 IS NULL OR date < ?2)
             ORDER BY date DESC, thread_id
             LIMIT ?3",
        )
        .unwrap();
    stmt.query_map(params![folder, before, i64::from(limit)], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get(6)?,
        ))
    })
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

/// The pre-v20 unified query, kept verbatim as the oracle.
fn oracle_unified(
    conn: &Connection,
    limit: u32,
) -> Vec<(String, String, i64, u32, u32, bool, String)> {
    let mut stmt = conn
        .prepare(
            "WITH scoped AS (
                 SELECT m.rowid AS rowid, m.account_id AS account_id, m.thread_id AS thread_id,
                        m.subject AS subject, m.date AS date,
                        m.has_attachments AS has_attachments, m.flags AS flags
                 FROM messages m
                 JOIN message_collections mc ON mc.message_id = m.id
                 JOIN folders f ON f.id = mc.folder_id AND f.kind = 'inbox'
             ),
             ranked AS (
                 SELECT account_id, thread_id, subject, date,
                     COUNT(*) OVER (PARTITION BY account_id, thread_id) AS message_count,
                     SUM(CASE WHEN (flags & 1) = 0 THEN 1 ELSE 0 END)
                         OVER (PARTITION BY account_id, thread_id) AS unread,
                     MAX(has_attachments) OVER (PARTITION BY account_id, thread_id)
                         AS any_attachments,
                     ROW_NUMBER() OVER (
                         PARTITION BY account_id, thread_id ORDER BY date DESC, rowid DESC
                     ) AS rank
                 FROM scoped
             )
             SELECT thread_id, account_id, date, message_count, unread, any_attachments, subject
             FROM ranked
             WHERE rank = 1
             ORDER BY date DESC, thread_id, account_id
             LIMIT ?1",
        )
        .unwrap();
    stmt.query_map(params![i64::from(limit)], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get(6)?,
        ))
    })
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

fn project(rows: &[Conversation]) -> Vec<(String, String, i64, u32, u32, bool, String)> {
    rows.iter()
        .map(|row| {
            (
                row.thread_id.0.clone(),
                row.account_id.0.clone(),
                row.date,
                row.message_count,
                row.unread,
                row.has_attachments,
                row.subject.clone(),
            )
        })
        .collect()
}

/// Deterministic pseudo-random generator so the fixture is reproducible.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self, bound: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % bound
    }
}

/// Two accounts; account `a` has an inbox, archive and a second inbox, and
/// threads span folders. Dates collide often to exercise tie-breaking.
fn seeded() -> (TempDir, Store) {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path().join("pige.db")).unwrap();
    store.migrate().unwrap();
    let a = account("a");
    let b = account("b");
    store.upsert_account(&a).unwrap();
    store.upsert_account(&b).unwrap();
    let folders = [
        folder("a-inbox", &a.id, FolderKind::Inbox),
        folder("a-archive", &a.id, FolderKind::Archive),
        folder("a-inbox2", &a.id, FolderKind::Inbox),
        folder("b-inbox", &b.id, FolderKind::Inbox),
    ];
    for folder in &folders {
        store.upsert_folder(folder).unwrap();
    }
    let mut rng = Lcg(42);
    for index in 0..600u32 {
        let target = &folders[rng.next(4) as usize];
        let thread = format!("t{}", rng.next(90));
        let date = 1_000 + rng.next(400) as i64;
        let stored = message(
            &format!("m{index}"),
            &target.account_id,
            &target.id,
            index + 1,
            &thread,
            date,
            rng.next(3) != 0,
            if rng.next(5) == 0 { "" } else { "preview" },
            rng.next(9) == 0,
        );
        store.upsert_message(&stored).unwrap();
        // Some copies also live in a second folder of the same account.
        if rng.next(6) == 0 {
            let other = folders
                .iter()
                .find(|f| f.account_id == target.account_id && f.id != target.id);
            if let Some(other) = other {
                store.add_membership(&stored.id, &other.id).unwrap();
            }
        }
    }
    (dir, store)
}

#[test]
fn folder_list_matches_the_whole_folder_oracle() {
    let (dir, store) = seeded();
    let conn = Connection::open(dir.path().join("pige.db")).unwrap();
    for folder in ["a-inbox", "a-archive", "a-inbox2", "b-inbox", "missing"] {
        for limit in [0, 1, 7, 20, 51, 1_000] {
            for before in [None, Some(1_200), Some(1_050), Some(1_000)] {
                let expected = oracle_folder(&conn, folder, limit, before);
                let actual = store
                    .conversations(&FolderId(folder.to_string()), limit, before)
                    .unwrap();
                assert_eq!(
                    project(&actual),
                    expected,
                    "folder {folder} limit {limit} before {before:?}"
                );
            }
        }
    }
}

#[test]
fn unified_list_matches_the_whole_inbox_oracle() {
    let (dir, store) = seeded();
    let conn = Connection::open(dir.path().join("pige.db")).unwrap();
    for limit in [0, 1, 5, 33, 51, 1_000] {
        let expected = oracle_unified(&conn, limit);
        let actual = store.unified_conversations(limit).unwrap();
        assert_eq!(project(&actual), expected, "limit {limit}");
    }
}

#[test]
fn a_date_change_reorders_the_list() {
    let (_dir, store) = seeded();
    let inbox = FolderId("b-inbox".to_string());
    let last = store
        .conversations(&inbox, 1_000, None)
        .unwrap()
        .pop()
        .expect("b-inbox has threads");
    let mut newest = store
        .messages_for_thread(&last.thread_id)
        .unwrap()
        .into_iter()
        .find(|message| message.account_id.0 == "b")
        .unwrap();
    newest.folder_id = Some(inbox.clone());
    newest.header.date = 99_999;
    store.upsert_message(&newest).unwrap();
    let first = &store.conversations(&inbox, 1, None).unwrap()[0];
    assert_eq!(first.thread_id, last.thread_id);
    assert_eq!(first.date, 99_999);
}

#[test]
fn list_walk_uses_the_folder_date_index() {
    let (dir, _store) = seeded();
    let conn = Connection::open(dir.path().join("pige.db")).unwrap();
    let plan: Vec<String> = conn
        .prepare(
            "EXPLAIN QUERY PLAN
             SELECT m.account_id, m.thread_id, mc.date
             FROM message_collections mc
             JOIN messages m ON m.id = mc.message_id
             WHERE mc.folder_id = ?1 AND ?2 IS NULL
             ORDER BY mc.date DESC",
        )
        .unwrap()
        .query_map(params!["a-inbox", Option::<i64>::None], |row| row.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let plan = plan.join("\n");
    assert!(
        plan.contains("message_collections_folder_date"),
        "unexpected plan:\n{plan}"
    );
    assert!(!plan.contains("TEMP B-TREE"), "walk must not sort:\n{plan}");
}

#[test]
fn contact_counts_match_distinct_cached_contacts() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path().join("pige.db")).unwrap();
    store.migrate().unwrap();
    let a = account("a");
    let b = account("b");
    store.upsert_account(&a).unwrap();
    store.upsert_account(&b).unwrap();
    let book = ContactSourceId::from("book".to_string());
    let other = ContactSourceId::from("other".to_string());
    let empty = ContactSourceId::from("empty".to_string());
    for source in [&book, &other, &empty] {
        store.upsert_contact_source(&a.id, source, None).unwrap();
    }
    store.upsert_contact_source(&b.id, &book, None).unwrap();
    let add = |account: &AccountId, source: &ContactSourceId, contact: &str, email: &str| {
        store
            .upsert_contact_email(
                account,
                source,
                &RemoteContactId::from(contact.to_string()),
                &Address::new(None, email),
            )
            .unwrap();
    };
    // Two addresses on one contact count once.
    add(&a.id, &book, "c1", "one@example.com");
    add(&a.id, &book, "c1", "one-alt@example.com");
    add(&a.id, &book, "c2", "two@example.com");
    add(&a.id, &other, "c1", "one@example.com");
    add(&b.id, &book, "c9", "nine@example.com");

    let counts = store.contact_counts(&a.id).unwrap();
    assert_eq!(counts.get(&book), Some(&2));
    assert_eq!(counts.get(&other), Some(&1));
    assert_eq!(counts.get(&empty), None);
    assert_eq!(store.contact_counts(&b.id).unwrap().get(&book), Some(&1));
    assert!(
        store
            .contact_counts(&AccountId("nobody".into()))
            .unwrap()
            .is_empty()
    );

    // Same numbers as counting distinct contacts from the loaded rows.
    let mut loaded =
        std::collections::HashMap::<ContactSourceId, std::collections::HashSet<_>>::new();
    for cached in store.contact_emails(&a.id).unwrap() {
        loaded
            .entry(cached.source)
            .or_default()
            .insert(cached.remote_contact);
    }
    for (source, contacts) in loaded {
        assert_eq!(counts.get(&source), Some(&(contacts.len() as u64)));
    }
}

#[test]
fn search_matches_word_prefixes_safely() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path().join("pige.db")).unwrap();
    store.migrate().unwrap();
    let a = account("a");
    store.upsert_account(&a).unwrap();
    let inbox = folder("a-inbox", &a.id, FolderKind::Inbox);
    store.upsert_folder(&inbox).unwrap();
    let mut invoice = message("m1", &a.id, &inbox.id, 1, "t1", 10, true, "", false);
    invoice.header.subject = "Your invoice from Acme".to_string();
    store.upsert_message(&invoice).unwrap();
    let mut other = message("m2", &a.id, &inbox.id, 2, "t2", 20, true, "", false);
    other.header.subject = "Lunch on Friday".to_string();
    store.upsert_message(&other).unwrap();

    let scope = SearchScope::AllAccounts;
    let hits = store.search("invo", &scope, 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].thread_id, ThreadId("t1".into()));
    // Every term is a prefix and terms combine conjunctively.
    assert_eq!(store.search("you inv ac", &scope, 10).unwrap().len(), 1);
    assert!(store.search("invo lunch", &scope, 10).unwrap().is_empty());
    assert_eq!(store.search("Fri", &scope, 10).unwrap().len(), 1);
    // Operator-looking or punctuation-only input never breaks the MATCH.
    for hostile in [
        "\"", "*", "invo*", "NEAR(", "a OR b", "-", "x:y", "^inv", "(()", "\"inv\"*", "subject:",
        "AND", "NOT inv",
    ] {
        store
            .search(hostile, &scope, 10)
            .unwrap_or_else(|error| panic!("query {hostile:?} failed: {error}"));
    }
    assert_eq!(store.search("^invo*", &scope, 10).unwrap().len(), 1);
}

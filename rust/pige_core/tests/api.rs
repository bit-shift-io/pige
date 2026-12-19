//! API surface tests: initialization, snapshots, account addition, sync
//! orchestration, unread rollups, and paging. A single global state backs the
//! API, so these tests serialize on `TEST_LOCK` and re-initialize per test.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use pige_core::{
    AccountId, Address, Body, Flags, Folder, FolderId, FolderKind, MessageHeader, MessageId,
    Security, ServerConfig, Store, StoredMessage, ThreadId, Uid,
    api::{self, AccountInput, Config, CoreEvent, DB_FILE_NAME, MessageBody, SyncStatus},
    html::{Block, Inline, MailDocument},
    platform::{
        BackupStore, CredentialStore,
        fake::{FakeCredentials, FakeNotifier, FakeOpener, FakeTransportFactory},
    },
    transport::{
        FakeTransport, FolderState, MessageStructure, MimeLeaf, RemoteFolder, RemoteMessage,
        UidRange,
    },
};
use rusqlite::Connection;
use tempfile::TempDir;
use tokio::sync::{Mutex, Semaphore};

static TEST_LOCK: Mutex<()> = Mutex::const_new(());

struct Harness {
    dir: TempDir,
    credentials: Arc<FakeCredentials>,
    notifier: Arc<FakeNotifier>,
    factory: Arc<FakeTransportFactory>,
    backups: Arc<pige_core::platform::fake::FakeBackupStore>,
}

impl Harness {
    fn new() -> Self {
        let dir = TempDir::new().expect("temp dir");
        let credentials = Arc::new(FakeCredentials::default());
        let notifier = Arc::new(FakeNotifier::default());
        let opener = Arc::new(FakeOpener::default());
        let factory = Arc::new(FakeTransportFactory::default());
        let backups = Arc::new(pige_core::platform::fake::FakeBackupStore::new());

        api::reset_for_tests();
        api::init(Config {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
            config_dir: dir.path().join("config"),
            credentials: credentials.clone(),
            notifier: notifier.clone(),
            opener,
            providers: Arc::new(pige_core::providers::imap::imap_registry(
                factory.clone(),
                credentials.clone(),
            )),
            transport: factory.clone(),
            backups: backups.clone(),
            auth: None,
        })
        .expect("init api");

        Self {
            dir,
            credentials,
            notifier,
            factory,
            backups,
        }
    }

    fn db_path(&self) -> PathBuf {
        self.dir.path().join("data").join(DB_FILE_NAME)
    }

    fn open_store(&self) -> Store {
        let store = Store::open(self.db_path()).expect("open seeded store");
        store.migrate().expect("migrate seeded store");
        store
    }
}

fn input(label: &str, email: &str) -> AccountInput {
    AccountInput {
        label: label.to_string(),
        email: email.to_string(),
        display_name: label.to_string(),
        username: email.to_string(),
        password: format!("secret-{label}"),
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
    }
}

fn folder(id: &str, account: &AccountId, name: &str, kind: FolderKind, unread: u32) -> Folder {
    Folder {
        id: FolderId(id.to_string()),
        account_id: account.clone(),
        name: name.to_string(),
        delimiter: Some("/".to_string()),
        kind,
        unread,
        total: unread,
        uidvalidity: Some(1),
        uidnext: Some(1),
    }
}

fn remote_message(uid: u32, subject: &str, from: &str) -> RemoteMessage {
    RemoteMessage {
        uid: Uid(uid),
        header: MessageHeader {
            message_id: Some(format!("<{uid}@example.com>")),
            in_reply_to: None,
            references: Vec::new(),
            subject: subject.to_string(),
            from: vec![Address::new(None, from)],
            to: Vec::new(),
            cc: Vec::new(),
            reply_to: Vec::new(),
            bcc: Vec::new(),
            date: i64::from(uid),
            size: 64,
        },
        flags: Flags::default(),
        size: 64,
    }
}

fn inbox_transport(messages: Vec<RemoteMessage>) -> FakeTransport {
    let count = messages.len() as u32;
    let uidnext = messages.iter().map(|m| m.uid.0).max().unwrap_or(0) + 1;
    FakeTransport {
        folders: vec![RemoteFolder {
            name: "INBOX".to_string(),
            delimiter: Some("/".to_string()),
            kind: FolderKind::Inbox,
            selectable: true,
        }],
        messages: HashMap::from([("INBOX".to_string(), messages)]),
        states: HashMap::from([(
            "INBOX".to_string(),
            FolderState {
                uidvalidity: 1,
                uidnext,
                exists: count,
                highest_modseq: None,
            },
        )]),
        ..FakeTransport::default()
    }
}

fn stored_message(folder: &Folder, uid: u32) -> StoredMessage {
    StoredMessage {
        id: MessageId(format!("message-{uid}")),
        account_id: folder.account_id.clone(),
        folder_id: Some(folder.id.clone()),
        uid: Some(Uid(uid)),
        uidvalidity: Some(1),
        header: MessageHeader {
            message_id: Some(format!("<{uid}@example.com>")),
            in_reply_to: None,
            references: Vec::new(),
            subject: format!("Subject {uid}"),
            from: vec![Address::new(None, "sender@example.com")],
            to: Vec::new(),
            cc: Vec::new(),
            reply_to: Vec::new(),
            bcc: Vec::new(),
            date: i64::from(uid),
            size: 64,
        },
        flags: Flags::default(),
        thread_id: ThreadId(format!("thread-{uid}")),
        snippet: format!("snippet {uid}"),
        has_attachments: false,
    }
}

/// Store one message with explicit display data. The local id is folder-scoped
/// so the same UID can exist in two accounts.
fn seed_conversation(
    store: &Store,
    folder: &Folder,
    uid: u32,
    date: i64,
    subject: &str,
    thread: &str,
) {
    let mut message = stored_message(folder, uid);
    message.id = MessageId(format!("{}-message-{uid}", folder.id.0));
    message.header.date = date;
    message.header.subject = subject.to_string();
    message.thread_id = ThreadId(thread.to_string());
    store.upsert_message(&message).unwrap();
}

#[tokio::test]
async fn add_account_appears_in_snapshot_with_no_folders() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let snapshot = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");

    assert_eq!(snapshot.accounts.len(), 1);
    assert_eq!(snapshot.accounts[0].label, "Personal");
    assert_eq!(snapshot.accounts[0].email, "ada@example.com");
    assert_eq!(snapshot.accounts[0].unread, 0);

    assert_eq!(snapshot.sections.len(), 1);
    assert_eq!(snapshot.sections[0].label, "Personal");
    assert_eq!(snapshot.sections[0].email, "ada@example.com");
    assert!(snapshot.sections[0].folders.is_empty());
    assert_eq!(snapshot.sections[0].unread, 0);

    assert_eq!(snapshot.unified_inbox_unread, 0);
    assert!(snapshot.unified_selected);
    assert_eq!(snapshot.selected_folder, None);
    assert!(snapshot.conversations.is_empty());
    assert_eq!(snapshot.status, SyncStatus::Idle);

    let id = snapshot.accounts[0].id.clone();
    assert_eq!(
        harness.credentials.get(&id).unwrap().as_deref(),
        Some("secret-Personal")
    );
    let persisted = harness.open_store().accounts().unwrap();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].email, "ada@example.com");
}

#[tokio::test]
async fn account_colors_are_persisted_and_exposed_in_snapshots() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let snapshot = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let id = snapshot.accounts[0].id.clone();
    assert!(
        pige_core::account::ACCOUNT_COLORS.contains(&snapshot.accounts[0].color.as_str()),
        "a new account gets a supported colour"
    );

    let chosen = pige_core::account::ACCOUNT_COLORS[3];
    let snapshot = api::set_account_color(&id, chosen)
        .await
        .expect("set colour");
    assert_eq!(snapshot.accounts[0].color, chosen);

    let path = harness.dir.path().join("config").join("pige.json");
    let document = pige_core::config::load(&path)
        .expect("read config")
        .expect("config exists");
    assert_eq!(document.accounts[0].color.as_deref(), Some(chosen));

    // "No colour" is a supported choice and survives a reload.
    let snapshot = api::set_account_color(&id, pige_core::account::NO_ACCOUNT_COLOR)
        .await
        .expect("clear colour");
    assert_eq!(
        snapshot.accounts[0].color,
        pige_core::account::NO_ACCOUNT_COLOR
    );
    let document = pige_core::config::load(&path)
        .expect("read config")
        .expect("config exists");
    assert_eq!(
        document.accounts[0].color.as_deref(),
        Some(pige_core::account::NO_ACCOUNT_COLOR)
    );
}

#[tokio::test]
async fn account_colors_must_come_from_the_supported_palette() {
    let _guard = TEST_LOCK.lock().await;
    Harness::new();

    let snapshot = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let id = snapshot.accounts[0].id.clone();
    let error = api::set_account_color(&id, "#123456")
        .await
        .expect_err("unsupported colour is rejected");
    assert!(
        error.contains("colour") || error.contains("color"),
        "{error}"
    );
    assert_eq!(
        api::snapshot().accounts[0].color,
        snapshot.accounts[0].color
    );
}

#[tokio::test]
async fn sync_does_not_notify_when_notifications_are_off() {
    use pige_core::settings::Settings;
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    api::save_settings(&Settings {
        notifications: false,
        ..Settings::default()
    })
    .unwrap();
    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .unwrap();
    let id = added.accounts[0].id.clone();
    harness.factory.add_transport(
        id.clone(),
        inbox_transport(vec![remote_message(1, "one", "a@example.com")]),
    );
    let mut events = api::subscribe();
    let synced = api::sync_account(&id).await.unwrap();
    assert_eq!(synced.conversations.len(), 1);
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|e| matches!(e, CoreEvent::NewMail(_)))
    );
    assert!(
        harness.notifier.notifications().is_empty(),
        "notifications were off"
    );
}

#[tokio::test]
async fn foreground_learning_reports_progress_without_notifications() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let id = added.accounts[0].id.clone();
    let messages = (1..=250)
        .map(|uid| remote_message(uid, &format!("history {uid}"), "sender@example.com"))
        .collect();
    harness
        .factory
        .add_transport(id.clone(), inbox_transport(messages));

    let initial = api::learning_progress(&id).expect("initial progress");
    assert!(!initial.complete);
    assert!(!initial.paused);

    let mut events = api::subscribe();
    let progress = api::learn_history_now(&id)
        .await
        .expect("foreground learning");
    assert!(progress.complete);
    assert_eq!(progress.scanned, 250);
    assert!(!progress.paused);

    let after = api::learning_progress(&id).expect("durable progress");
    assert!(after.complete);
    assert_eq!(after.scanned, 250);
    assert!(!after.paused);

    assert!(
        harness.notifier.notifications().is_empty(),
        "history must never post a new-mail notification"
    );
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .all(|event| !matches!(event, CoreEvent::NewMail(_))),
        "history must never emit a new-mail event"
    );
    assert!(
        api::snapshot().conversations.is_empty(),
        "history headers must not enter the visible cache"
    );
    assert!(
        api::learning_progress(&AccountId("missing".to_string())).is_err(),
        "unknown accounts are rejected"
    );
}

#[tokio::test]
async fn sync_all_updates_snapshot_and_emits_new_mail() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let id = added.accounts[0].id.clone();

    harness.factory.add_transport(
        id.clone(),
        inbox_transport(vec![
            remote_message(1, "one", "a@example.com"),
            remote_message(2, "two", "b@example.com"),
        ]),
    );

    let mut events = api::subscribe();
    let snapshot = api::sync_all().await.expect("sync all");

    assert_eq!(snapshot.status, SyncStatus::Idle);
    assert_eq!(snapshot.sections.len(), 1);
    assert_eq!(snapshot.sections[0].account_id, id);
    assert_eq!(snapshot.sections[0].folders.len(), 1);
    assert_eq!(
        snapshot.sections[0].folders[0].name, "Inbox",
        "INBOX displays as Inbox"
    );
    assert_eq!(snapshot.sections[0].folders[0].unread, 2);
    assert_eq!(snapshot.sections[0].unread, 2);
    assert_eq!(snapshot.unified_inbox_unread, 2);
    assert_eq!(snapshot.conversations.len(), 2);
    assert!(snapshot.unified_selected);
    assert_eq!(snapshot.selected_folder, None);
    assert_eq!(snapshot.conversations[0].subject, "two");

    let mut seen = Vec::new();
    while let Ok(event) = events.try_recv() {
        seen.push(event);
    }

    let started = seen
        .iter()
        .position(|event| matches!(event, CoreEvent::SyncStarted { account } if account == &id))
        .expect("sync started event");
    let new_mail = seen
        .iter()
        .position(|event| matches!(event, CoreEvent::NewMail(mail) if mail.subject == "two"))
        .expect("new mail event");
    let finished = seen
        .iter()
        .position(
            |event| matches!(event, CoreEvent::SyncFinished { account, new_mail } if account == &id && *new_mail == 2),
        )
        .expect("sync finished event");

    assert!(started < new_mail);
    assert!(new_mail < finished);
    assert!(
        seen.iter()
            .any(|event| matches!(event, CoreEvent::SnapshotChanged))
    );
    assert_eq!(harness.notifier.notifications().len(), 2);
}

#[tokio::test]
async fn snapshot_keeps_unified_inbox_separate_from_account_sections() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let first = api::add_account(input("Work", "work@example.com"))
        .await
        .expect("first account");
    let first_id = first.accounts[0].id.clone();
    let second = api::add_account(input("Personal", "me@example.com"))
        .await
        .expect("second account");
    let second_id = second.accounts[1].id.clone();

    let store = harness.open_store();
    store
        .upsert_folder(&folder(
            "work-inbox",
            &first_id,
            "INBOX",
            FolderKind::Inbox,
            1,
        ))
        .unwrap();
    store
        .upsert_folder(&folder(
            "personal-inbox",
            &second_id,
            "INBOX",
            FolderKind::Inbox,
            2,
        ))
        .unwrap();

    let snapshot = api::snapshot();

    // The unified inbox is a top-level rollup, not an account section, and the
    // section list preserves the account navigation order (sort_order).
    assert_eq!(snapshot.unified_inbox_unread, 3);
    assert_eq!(
        snapshot
            .sections
            .iter()
            .map(|section| section.label.as_str())
            .collect::<Vec<_>>(),
        vec!["Work", "Personal"]
    );
    assert_eq!(
        snapshot
            .accounts
            .iter()
            .map(|account| account.label.as_str())
            .collect::<Vec<_>>(),
        vec!["Work", "Personal"]
    );
    assert!(
        snapshot
            .sections
            .iter()
            .all(|section| !section.folders.is_empty())
    );
}

#[tokio::test]
async fn unified_selection_merges_inbox_conversations_across_accounts() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let work = api::add_account(input("Work", "work@example.com"))
        .await
        .expect("work account");
    let work_id = work.accounts[0].id.clone();
    let personal = api::add_account(input("Personal", "me@example.com"))
        .await
        .expect("personal account");
    let personal_id = personal.accounts[1].id.clone();

    let store = harness.open_store();
    let work_inbox = folder("work-inbox", &work_id, "INBOX", FolderKind::Inbox, 0);
    let personal_inbox = folder(
        "personal-inbox",
        &personal_id,
        "INBOX",
        FolderKind::Inbox,
        0,
    );
    let work_sent = folder("work-sent", &work_id, "Sent", FolderKind::Sent, 0);
    for item in [&work_inbox, &personal_inbox, &work_sent] {
        store.upsert_folder(item).unwrap();
    }

    seed_conversation(&store, &work_inbox, 1, 100, "work 100", "thread-work-100");
    seed_conversation(&store, &work_inbox, 2, 400, "work 400", "thread-work-400");
    seed_conversation(&store, &work_inbox, 10, 900, "work tie", "thread-z");
    seed_conversation(
        &store,
        &personal_inbox,
        1,
        300,
        "personal 300",
        "thread-personal-300",
    );
    seed_conversation(
        &store,
        &personal_inbox,
        2,
        200,
        "personal 200",
        "thread-personal-200",
    );
    seed_conversation(&store, &personal_inbox, 10, 900, "personal tie", "thread-a");
    seed_conversation(&store, &work_sent, 3, 1_000, "sent ignored", "thread-sent");

    let snapshot = api::select_unified().await.expect("select unified");

    assert!(snapshot.unified_selected);
    assert_eq!(snapshot.selected_folder, None);
    assert_eq!(
        snapshot
            .conversations
            .iter()
            .map(|conversation| conversation.subject.as_str())
            .collect::<Vec<_>>(),
        vec![
            "personal tie",
            "work tie",
            "work 400",
            "personal 300",
            "personal 200",
            "work 100",
        ]
    );
    assert_eq!(
        snapshot
            .conversations
            .iter()
            .map(|conversation| conversation.account_id.clone())
            .collect::<Vec<_>>(),
        vec![
            personal_id.clone(),
            work_id.clone(),
            work_id.clone(),
            personal_id.clone(),
            personal_id.clone(),
            work_id.clone(),
        ]
    );
}

#[tokio::test]
async fn selecting_unified_and_a_folder_switch_the_active_view() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();
    let store = harness.open_store();
    let inbox = folder("inbox", &account_id, "INBOX", FolderKind::Inbox, 0);
    store.upsert_folder(&inbox).unwrap();
    seed_conversation(&store, &inbox, 1, 10, "hello", "thread-hello");

    let unified = api::select_unified().await.expect("select unified");
    assert!(unified.unified_selected);
    assert_eq!(unified.selected_folder, None);
    assert_eq!(unified.conversations.len(), 1);

    let selected = api::select_folder(&inbox.id).await.expect("select folder");
    assert!(!selected.unified_selected);
    assert_eq!(selected.selected_folder.as_ref(), Some(&inbox.id));

    let unified_again = api::select_unified().await.expect("select unified again");
    assert!(unified_again.unified_selected);
    assert_eq!(unified_again.selected_folder, None);
}

#[tokio::test]
async fn unified_selection_pages_the_merged_cached_list() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let first = api::add_account(input("Work", "work@example.com"))
        .await
        .expect("first account");
    let first_id = first.accounts[0].id.clone();
    let second = api::add_account(input("Personal", "me@example.com"))
        .await
        .expect("second account");
    let second_id = second.accounts[1].id.clone();

    let store = harness.open_store();
    let first_inbox = folder("a-inbox", &first_id, "INBOX", FolderKind::Inbox, 0);
    let second_inbox = folder("b-inbox", &second_id, "INBOX", FolderKind::Inbox, 0);
    store.upsert_folder(&first_inbox).unwrap();
    store.upsert_folder(&second_inbox).unwrap();

    for uid in 1..=160 {
        seed_conversation(
            &store,
            &first_inbox,
            uid,
            i64::from(uid),
            &format!("first {uid}"),
            &format!("first-thread-{uid}"),
        );
        seed_conversation(
            &store,
            &second_inbox,
            uid,
            i64::from(uid) + 160,
            &format!("second {uid}"),
            &format!("second-thread-{uid}"),
        );
    }

    let snapshot = api::select_unified().await.expect("select unified");
    assert_eq!(snapshot.conversations.len(), 300);
    assert!(snapshot.has_more);
    assert_eq!(snapshot.conversations.first().unwrap().date, 320);
    assert_eq!(snapshot.conversations.last().unwrap().date, 21);

    let snapshot = api::load_older_unified().await.expect("load older unified");
    assert_eq!(snapshot.conversations.len(), 320);
    assert!(!snapshot.has_more);
    assert_eq!(snapshot.conversations.last().unwrap().date, 1);
}

#[tokio::test]
async fn unread_rollups_cover_folder_account_and_unified_inbox() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let first = api::add_account(input("Work", "work@example.com"))
        .await
        .expect("first account");
    let first_id = first.accounts[0].id.clone();
    let second = api::add_account(input("Personal", "me@example.com"))
        .await
        .expect("second account");
    let second_id = second.accounts[1].id.clone();

    let store = harness.open_store();
    store
        .upsert_folder(&folder(
            "work-inbox",
            &first_id,
            "INBOX",
            FolderKind::Inbox,
            2,
        ))
        .unwrap();
    store
        .upsert_folder(&folder("work-sent", &first_id, "Sent", FolderKind::Sent, 1))
        .unwrap();
    store
        .upsert_folder(&folder(
            "personal-inbox",
            &second_id,
            "INBOX",
            FolderKind::Inbox,
            3,
        ))
        .unwrap();

    let snapshot = api::snapshot();
    assert_eq!(snapshot.sections.len(), 2);

    let work = &snapshot.sections[0];
    assert_eq!(work.unread, 3);
    assert_eq!(snapshot.accounts[0].unread, 3);
    let inbox = work
        .folders
        .iter()
        .find(|folder| folder.name == "Inbox")
        .expect("work inbox");
    assert_eq!(inbox.unread, 2);
    let sent = work
        .folders
        .iter()
        .find(|folder| folder.name == "Sent")
        .expect("work sent");
    assert_eq!(sent.unread, 1);

    let personal = &snapshot.sections[1];
    assert_eq!(personal.unread, 3);
    assert_eq!(snapshot.accounts[1].unread, 3);

    // Unified inbox counts only Inbox folders: 2 + 3, not Sent.
    assert_eq!(snapshot.unified_inbox_unread, 5);
}

#[tokio::test]
async fn sync_all_continues_when_one_account_fails() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let good = api::add_account(input("Good", "good@example.com"))
        .await
        .expect("good account");
    let good_id = good.accounts[0].id.clone();
    let bad = api::add_account(input("Bad", "bad@example.com"))
        .await
        .expect("bad account");
    let bad_id = bad.accounts[1].id.clone();

    harness.factory.add_transport(
        good_id.clone(),
        inbox_transport(vec![remote_message(1, "hello", "friend@example.com")]),
    );
    harness.factory.fail_imap(bad_id.clone());

    let mut events = api::subscribe();
    let snapshot = api::sync_all().await.expect("sync all keeps going");

    assert_eq!(snapshot.accounts.len(), 2);
    let good_section = snapshot
        .sections
        .iter()
        .find(|section| section.account_id == good_id)
        .expect("good section");
    let bad_section = snapshot
        .sections
        .iter()
        .find(|section| section.account_id == bad_id)
        .expect("bad section");
    assert_eq!(good_section.folders.len(), 1);
    assert!(bad_section.folders.is_empty());
    assert_eq!(snapshot.unified_inbox_unread, 1);
    assert_eq!(snapshot.status, SyncStatus::Idle);

    let mut saw_error = false;
    while let Ok(event) = events.try_recv() {
        if let CoreEvent::Error(message) = event {
            saw_error = true;
            assert!(message.contains("Bad") || message.contains(&bad_id.0));
        }
    }
    assert!(saw_error, "a failed account must emit an error event");
}

#[tokio::test]
async fn load_older_extends_the_current_list() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();

    let store = harness.open_store();
    let inbox = Folder {
        id: FolderId("inbox".to_string()),
        account_id: account_id.clone(),
        name: "INBOX".to_string(),
        delimiter: Some("/".to_string()),
        kind: FolderKind::Inbox,
        unread: 0,
        total: 400,
        uidvalidity: Some(1),
        uidnext: Some(401),
    };
    store.upsert_folder(&inbox).unwrap();
    for uid in 1..=400 {
        store.upsert_message(&stored_message(&inbox, uid)).unwrap();
    }

    let snapshot = api::select_folder(&inbox.id).await.expect("select folder");
    assert_eq!(snapshot.selected_folder.as_ref(), Some(&inbox.id));
    assert_eq!(snapshot.conversations.len(), 300);
    assert!(snapshot.has_more);
    assert_eq!(snapshot.conversations.first().unwrap().date, 400);
    assert_eq!(snapshot.conversations.last().unwrap().date, 101);

    let snapshot = api::load_older(&inbox.id).await.expect("load older");
    assert_eq!(snapshot.conversations.len(), 400);
    assert!(!snapshot.has_more);
    assert_eq!(snapshot.conversations.last().unwrap().date, 1);
}

#[tokio::test]
async fn load_older_backfills_remote_mail_when_cache_is_exhausted() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();

    // 400 remote messages, but the initial sync window only caches the newest
    // 300. Older rows must come from the server, not a pre-seeded database.
    let messages = (1..=400)
        .map(|uid| remote_message(uid, &format!("Subject {uid}"), "sender@example.com"))
        .collect();
    harness
        .factory
        .add_transport(account_id.clone(), inbox_transport(messages));

    let snapshot = api::sync_all().await.expect("initial sync");
    assert_eq!(snapshot.conversations.len(), 300);
    // Unified paging is cached-only for now; the server hint lives on the
    // folder view below.
    assert!(!snapshot.has_more);
    let inbox = snapshot
        .sections
        .first()
        .and_then(|section| section.folders.first())
        .map(|folder| folder.id.clone())
        .expect("synced inbox");
    let snapshot = api::select_folder(&inbox).await.expect("select inbox");
    assert_eq!(snapshot.conversations.len(), 300);
    assert!(snapshot.has_more);

    let snapshot = api::load_older(&inbox).await.expect("backfill older");
    assert_eq!(snapshot.conversations.len(), 400);
    assert!(!snapshot.has_more);

    let transport = harness
        .factory
        .transport(&account_id)
        .await
        .expect("shared fake transport");
    assert!(
        transport.fetch_headers_calls.iter().any(|(name, range)| {
            name == "INBOX"
                && *range
                    == UidRange {
                        from: Uid(1),
                        to: Uid(100),
                    }
        }),
        "expected a backfill fetch for UIDs 1..=100, got {:?}",
        transport.fetch_headers_calls
    );
}

#[tokio::test]
async fn load_older_threads_reference_chain_before_subject_fallback() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();

    let store = harness.open_store();
    let inbox = Folder {
        id: FolderId("inbox".to_string()),
        account_id: account_id.clone(),
        name: "INBOX".to_string(),
        delimiter: Some("/".to_string()),
        kind: FolderKind::Inbox,
        unread: 0,
        total: 3,
        uidvalidity: Some(1),
        uidnext: Some(4),
    };
    store.upsert_folder(&inbox).unwrap();

    // Only the newest message is cached; the older reference chain must come
    // from the backfill path.
    let mut newest = stored_message(&inbox, 3);
    newest.header.date = 3_000;
    newest.header.subject = "Newest".to_string();
    newest.thread_id = ThreadId("newest-thread".to_string());
    store.upsert_message(&newest).unwrap();

    let parent = remote_message(1, "Alpha", "alice@example.com");
    let mut child = remote_message(2, "Beta", "bob@example.com");
    child.header.references = vec!["<1@example.com>".to_string()];
    child.header.in_reply_to = Some("<1@example.com>".to_string());
    harness
        .factory
        .add_transport(account_id, inbox_transport(vec![parent, child]));

    let snapshot = api::select_folder(&inbox.id).await.expect("select inbox");
    assert_eq!(snapshot.conversations.len(), 1);
    let snapshot = api::load_older(&inbox.id).await.expect("backfill older");
    assert_eq!(snapshot.conversations.len(), 2);

    let messages = harness
        .open_store()
        .messages(&inbox.id, 10, None)
        .expect("read cached messages");
    let parent = messages
        .iter()
        .find(|message| message.uid == Some(Uid(1)))
        .expect("backfilled parent");
    let child = messages
        .iter()
        .find(|message| message.uid == Some(Uid(2)))
        .expect("backfilled child");

    // Alpha and Beta must join through References, not the subject fallback.
    assert_eq!(
        parent.thread_id, child.thread_id,
        "backfill must assign parents before their replies"
    );
}

#[tokio::test]
async fn load_older_handles_duplicate_timestamps() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();

    let store = harness.open_store();
    let inbox = Folder {
        id: FolderId("inbox".to_string()),
        account_id,
        name: "INBOX".to_string(),
        delimiter: Some("/".to_string()),
        kind: FolderKind::Inbox,
        unread: 0,
        total: 350,
        uidvalidity: Some(1),
        uidnext: Some(351),
    };
    store.upsert_folder(&inbox).unwrap();
    for uid in 1..=350 {
        let mut message = stored_message(&inbox, uid);
        message.header.date = 1_700_000_000;
        store.upsert_message(&message).unwrap();
    }

    let snapshot = api::select_folder(&inbox.id).await.expect("select folder");
    assert_eq!(snapshot.conversations.len(), 300);
    assert!(snapshot.has_more);

    let snapshot = api::load_older(&inbox.id).await.expect("load older");
    assert_eq!(snapshot.conversations.len(), 350);
    assert!(!snapshot.has_more);
}

#[tokio::test]
async fn sync_account_syncs_only_the_requested_account() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();
    harness.factory.add_transport(
        account_id.clone(),
        inbox_transport(vec![remote_message(1, "hello", "friend@example.com")]),
    );

    let mut events = api::subscribe();
    let snapshot = api::sync_account(&account_id)
        .await
        .expect("sync one account");

    assert_eq!(snapshot.conversations.len(), 1);
    assert_eq!(snapshot.unified_inbox_unread, 1);
    let mut started = false;
    let mut finished = false;
    while let Ok(event) = events.try_recv() {
        match event {
            CoreEvent::SyncStarted { account } if account == account_id => started = true,
            CoreEvent::SyncFinished {
                account,
                new_mail: 1,
            } if account == account_id => finished = true,
            _ => {}
        }
    }
    assert!(started && finished);
}

#[tokio::test]
async fn sync_all_errors_when_every_account_fails() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Bad", "bad@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();
    harness.factory.fail_imap(account_id);

    let error = api::sync_all().await.expect_err("all accounts failed");
    // The provider boundary redacts the transport failure to a safe message.
    assert!(error.contains("could not connect"), "got {error}");
    assert!(matches!(api::snapshot().status, SyncStatus::Error(_)));
}

#[tokio::test]
async fn add_account_credential_failure_leaves_no_partial_account() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    harness.credentials.fail_next_set();

    let error = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect_err("credential write failed");
    assert!(error.contains("store password"));
    assert!(api::snapshot().accounts.is_empty());
    assert!(harness.credentials.deleted().is_empty());
}

#[tokio::test]
async fn add_account_store_failure_rolls_back_credential() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let conn = Connection::open(harness.db_path()).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_account_insert BEFORE INSERT ON accounts
         BEGIN SELECT RAISE(FAIL, 'forced insert failure'); END;",
    )
    .unwrap();

    let error = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect_err("account insert failed");
    // The document is saved first, then the SQLite mirror is rebuilt; a mirror
    // failure rolls the document and the credential back.
    assert!(error.contains("update account cache"), "{error}");
    assert!(api::snapshot().accounts.is_empty());
    assert_eq!(harness.credentials.deleted().len(), 1);
}

#[tokio::test]
async fn add_account_reports_credential_rollback_failure() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let conn = Connection::open(harness.db_path()).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_account_insert BEFORE INSERT ON accounts
         BEGIN SELECT RAISE(FAIL, 'forced insert failure'); END;",
    )
    .unwrap();
    harness.credentials.fail_delete();

    let error = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect_err("account insert failed");
    assert!(error.contains("credential rollback failed"));
    assert_eq!(harness.credentials.deleted().len(), 1);
}

#[tokio::test]
async fn add_account_keeps_password_out_of_sqlite() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let snapshot = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let id = snapshot.accounts[0].id.clone();
    assert_eq!(
        harness.credentials.secret(&id).as_deref(),
        Some("secret-Personal")
    );

    let needle = b"secret-Personal";
    assert_no_secret_in_dir(&harness.dir.path().join("data"), needle);
}

#[tokio::test]
async fn overlapping_sync_calls_do_not_duplicate_new_mail() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();
    harness.factory.add_transport(
        account_id,
        inbox_transport(vec![
            remote_message(1, "one", "a@example.com"),
            remote_message(2, "two", "b@example.com"),
        ]),
    );

    let mut events = api::subscribe();
    let (first, second) = tokio::join!(api::sync_all(), api::sync_all());
    first.expect("first sync");
    second.expect("second sync");

    assert_eq!(api::snapshot().conversations.len(), 2);
    let mut new_mail = 0;
    while let Ok(event) = events.try_recv() {
        if matches!(event, CoreEvent::NewMail(_)) {
            new_mail += 1;
        }
    }
    assert_eq!(new_mail, 2, "new mail must only be announced once");
    assert_eq!(harness.notifier.notifications().len(), 2);
}

#[tokio::test]
async fn snapshot_reads_are_consistent_during_writes() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let first = api::add_account(input("Work", "work@example.com"))
        .await
        .expect("first account");
    let first_id = first.accounts[0].id.clone();
    let second = api::add_account(input("Personal", "me@example.com"))
        .await
        .expect("second account");
    let second_id = second.accounts[1].id.clone();

    let store = harness.open_store();
    store
        .upsert_folder(&folder("a-inbox", &first_id, "INBOX", FolderKind::Inbox, 1))
        .unwrap();
    store
        .upsert_folder(&folder(
            "b-inbox",
            &second_id,
            "INBOX",
            FolderKind::Inbox,
            1,
        ))
        .unwrap();

    let db_path = harness.db_path();
    let writer = thread::spawn(move || {
        let conn = Connection::open(db_path).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        for step in 0..200 {
            let unread = if step % 2 == 0 { 2 } else { 1 };
            let tx = conn.unchecked_transaction().unwrap();
            tx.execute(
                "UPDATE folders SET unread = ?1 WHERE id = 'a-inbox'",
                [unread],
            )
            .unwrap();
            tx.execute(
                "UPDATE folders SET unread = ?1 WHERE id = 'b-inbox'",
                [unread],
            )
            .unwrap();
            tx.commit().unwrap();
        }
    });

    for _ in 0..1_000 {
        let snapshot = api::snapshot();
        assert!(
            snapshot.unified_inbox_unread == 2 || snapshot.unified_inbox_unread == 4,
            "snapshot mixed two committed folder states: {}",
            snapshot.unified_inbox_unread
        );
    }
    writer.join().unwrap();
}

#[tokio::test]
async fn snapshot_revisions_increase_across_selection_changes() {
    let _guard = TEST_LOCK.lock().await;
    let _harness = Harness::new();
    let first = api::snapshot();
    let selected = api::select_unified().await.unwrap();
    let latest = api::snapshot();
    assert!(first.revision > 0);
    assert!(selected.revision > first.revision);
    assert!(latest.revision > selected.revision);
}

#[tokio::test]
async fn prefetch_skips_reused_uids_from_a_different_mailbox_epoch() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account = seed_prefetch(&harness, b"Subject: wrong\r\n\r\nwrong message").await;
    let mut transport = harness.factory.transport(&account).await.unwrap();
    transport.states.insert(
        "INBOX".into(),
        FolderState {
            uidvalidity: 2,
            uidnext: 2,
            exists: 1,
            highest_modseq: None,
        },
    );
    harness.factory.add_transport(account.clone(), transport);
    api::prefetch_bodies().await;
    assert!(
        harness
            .factory
            .transport(&account)
            .await
            .unwrap()
            .fetch_body_calls
            .is_empty()
    );
    assert!(
        harness
            .open_store()
            .body(&MessageId("inbox-message-1".into()))
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn prefetch_does_not_cache_when_local_message_epoch_changes_during_fetch() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account = seed_prefetch(&harness, b"Subject: old\r\n\r\nold epoch").await;
    let started = Arc::new(Semaphore::new(0));
    let pause = Arc::new(Semaphore::new(0));
    let mut transport = harness.factory.transport(&account).await.unwrap();
    transport.fetch_body_started = Some(started.clone());
    transport.fetch_body_pause = Some(pause.clone());
    harness.factory.add_transport(account.clone(), transport);
    let prefetch = tokio::spawn(api::prefetch_bodies());
    let _ = started.acquire().await.unwrap();
    let store = harness.open_store();
    store.reset_folder(&account, "INBOX", 2).unwrap();
    let inbox = store.folders(&account).unwrap().remove(0);
    let mut replacement = stored_message(&inbox, 1);
    replacement.id = MessageId("inbox-message-1".into());
    replacement.uidvalidity = Some(2);
    store.upsert_message(&replacement).unwrap();
    pause.add_permits(1);
    prefetch.await.unwrap();
    assert!(
        store.body(&replacement.id).unwrap().is_none(),
        "old epoch bytes cannot attach to a reused local id"
    );
}

#[tokio::test]
async fn prefetch_stops_after_account_removal_restore_or_reset() {
    let _guard = TEST_LOCK.lock().await;
    for action in ["remove", "restore", "reset"] {
        let harness = Harness::new();
        let account = seed_prefetch(&harness, b"Subject: A\r\n\r\nbody").await;
        let store = harness.open_store();
        let inbox = store.folders(&account).unwrap().remove(0);
        seed_conversation(&store, &inbox, 2, 2, "B", "thread-b");
        let started = Arc::new(Semaphore::new(0));
        let pause = Arc::new(Semaphore::new(0));
        let mut transport = harness.factory.transport(&account).await.unwrap();
        transport.fetch_body_started = Some(started.clone());
        transport.fetch_body_pause = Some(pause.clone());
        harness.factory.add_transport(account.clone(), transport);
        let prefetch = tokio::spawn(api::prefetch_bodies());
        let permit = started.acquire().await.unwrap();
        permit.forget();
        match action {
            "remove" => {
                api::remove_account(&account).await.unwrap();
            }
            "restore" => {
                use pige_core::platform::BackupStore;
                let name = "pige-backup-2026-10-21-140530.json";
                harness
                    .backups
                    .write(name, &backup_document(vec![], true))
                    .unwrap();
                api::restore_config(name.into()).await.unwrap();
            }
            _ => {
                api::factory_reset().await.unwrap();
            }
        }
        pause.add_permits(1);
        prefetch.await.unwrap();
        assert_eq!(
            harness
                .factory
                .transport(&account)
                .await
                .unwrap()
                .fetch_body_calls
                .len(),
            1,
            "{action} must prevent the next fetch"
        );
        assert!(
            store
                .body(&MessageId("inbox-message-2".into()))
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn prefetch_caches_inbox_bodies_when_enabled() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account = seed_prefetch(&harness, b"Content-Type: text/plain\r\n\r\nprefetched").await;
    let store = harness.open_store();
    let inbox = store.folders(&account).unwrap().remove(0);
    let mut boundary = stored_message(&inbox, 2);
    boundary.id = MessageId("boundary".into());
    boundary.thread_id = ThreadId("boundary".into());
    boundary.header.size = 10 * 1024 * 1024;
    store.upsert_message(&boundary).unwrap();
    let mut oversized = boundary.clone();
    oversized.id = MessageId("oversized".into());
    oversized.thread_id = ThreadId("oversized".into());
    oversized.uid = Some(Uid(3));
    oversized.header.size += 1;
    store.upsert_message(&oversized).unwrap();
    api::prefetch_bodies().await;
    assert!(
        store
            .body(&MessageId("inbox-message-1".into()))
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store
            .message(&MessageId("inbox-message-1".into()))
            .unwrap()
            .unwrap()
            .snippet,
        "prefetched",
        "a cached decoded body must repair the list preview"
    );
    let transport = harness.factory.transport(&account).await.unwrap();
    assert!(
        transport
            .fetch_body_calls
            .contains(&("INBOX".into(), Uid(2))),
        "exact size cap is fetched"
    );
    assert!(
        !transport
            .fetch_body_calls
            .contains(&("INBOX".into(), Uid(3))),
        "over cap is not fetched"
    );
    assert_eq!(
        transport
            .fetch_body_calls
            .iter()
            .filter(|(_, uid)| *uid == Uid(1))
            .count(),
        1
    );
    assert!(store.body(&oversized.id).unwrap().is_none());
}

#[tokio::test]
async fn block_sender_persists_normalised_addresses_without_duplicates() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    api::block_sender("  Bob@Example.com ").unwrap();
    api::block_sender("bob@example.com").unwrap();
    assert!(api::block_sender("not-an-address").is_err());
    assert!(api::block_sender("   ").is_err());

    let path = pige_core::config::document_path(&harness.dir.path().join("config"));
    let document = pige_core::config::load(&path).unwrap().unwrap();
    assert_eq!(
        document.blocked_senders,
        vec!["bob@example.com".to_string()]
    );
}

async fn seed_prefetch(harness: &Harness, raw: &[u8]) -> AccountId {
    let account = api::add_account(input("A", "a@example.com"))
        .await
        .unwrap()
        .accounts[0]
        .id
        .clone();
    let store = harness.open_store();
    let inbox = folder("inbox", &account, "INBOX", FolderKind::Inbox, 0);
    store.upsert_folder(&inbox).unwrap();
    seed_conversation(&store, &inbox, 1, 1, "A", "thread-a");
    harness.factory.add_transport(
        account.clone(),
        FakeTransport {
            // The provider adapter resolves the Archive/Trash destinations by
            // listing folders, so the scripted server advertises them.
            folders: vec![
                RemoteFolder {
                    name: "INBOX".to_string(),
                    delimiter: Some("/".to_string()),
                    kind: FolderKind::Inbox,
                    selectable: true,
                },
                RemoteFolder {
                    name: "Archive".to_string(),
                    delimiter: Some("/".to_string()),
                    kind: FolderKind::Archive,
                    selectable: true,
                },
                RemoteFolder {
                    name: "Trash".to_string(),
                    delimiter: Some("/".to_string()),
                    kind: FolderKind::Trash,
                    selectable: true,
                },
            ],
            bodies: HashMap::from([("INBOX".into(), HashMap::from([(Uid(1), raw.to_vec())]))]),
            ..FakeTransport::default()
        },
    );
    account
}

#[tokio::test]
async fn prefetch_fetches_nothing_when_disabled() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account = seed_prefetch(&harness, b"Subject: A\r\n\r\nbody").await;
    api::save_settings(&api::Settings {
        prefetch_bodies: false,
        ..api::Settings::default()
    })
    .unwrap();
    api::prefetch_bodies().await;
    assert!(
        harness
            .factory
            .transport(&account)
            .await
            .unwrap()
            .fetch_body_calls
            .is_empty()
    );
    assert!(
        harness
            .open_store()
            .body(&MessageId("inbox-message-1".into()))
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn prefetch_marks_unreadable_bodies_and_does_not_refetch() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account = seed_prefetch(
        &harness,
        b"Content-Type: application/octet-stream\r\n\r\nbinary",
    )
    .await;
    api::prefetch_bodies().await;
    assert!(
        harness
            .open_store()
            .body(&MessageId("inbox-message-1".into()))
            .unwrap()
            .is_none()
    );
    assert!(
        harness
            .open_store()
            .prefetch_candidates(10 * 1024 * 1024, 50)
            .unwrap()
            .is_empty()
    );
    api::prefetch_bodies().await;
    assert_eq!(
        harness
            .factory
            .transport(&account)
            .await
            .unwrap()
            .fetch_body_calls
            .len(),
        1
    );
}

/// One INBOX transport advertising `messages` with `bodies` served by
/// `fetch_body`: the seed for a sync pass that will report new mail.
fn new_mail_transport(messages: Vec<RemoteMessage>, bodies: Vec<(Uid, Vec<u8>)>) -> FakeTransport {
    let count = messages.len() as u32;
    let uidnext = messages.iter().map(|m| m.uid.0).max().unwrap_or(0) + 1;
    FakeTransport {
        folders: vec![RemoteFolder {
            name: "INBOX".to_string(),
            delimiter: Some("/".to_string()),
            kind: FolderKind::Inbox,
            selectable: true,
        }],
        messages: HashMap::from([("INBOX".to_string(), messages)]),
        states: HashMap::from([(
            "INBOX".to_string(),
            FolderState {
                uidvalidity: 1,
                uidnext,
                exists: count,
                highest_modseq: None,
            },
        )]),
        bodies: HashMap::from([(
            "INBOX".to_string(),
            bodies.into_iter().collect::<HashMap<_, _>>(),
        )]),
        ..FakeTransport::default()
    }
}

#[tokio::test]
async fn sync_all_prefetches_new_mail_bodies() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account = api::add_account(input("A", "a@example.com"))
        .await
        .unwrap()
        .accounts[0]
        .id
        .clone();
    harness.factory.add_transport(
        account.clone(),
        new_mail_transport(
            vec![remote_message(1, "hello", "a@example.com")],
            vec![(Uid(1), b"Subject: hello\r\n\r\nwarm body".to_vec())],
        ),
    );

    let snapshot = api::sync_all().await.expect("sync succeeds");

    let transport = harness.factory.transport(&account).await.unwrap();
    assert_eq!(
        transport.fetch_body_calls,
        vec![("INBOX".to_string(), Uid(1))],
        "the new message's body is downloaded in the same pass"
    );
    let store = harness.open_store();
    let inbox = &store.folders(&account).unwrap()[0];
    let stored = store.messages(&inbox.id, 10, None).unwrap();
    assert_eq!(stored.len(), 1);
    let body = store.body(&stored[0].id).unwrap().expect("body cached");
    assert!(body.plain_text.unwrap_or_default().contains("warm body"));
    let _ = snapshot;

    // A second pass has no new mail and must not refetch.
    api::sync_all().await.expect("second sync");
    let transport = harness.factory.transport(&account).await.unwrap();
    assert_eq!(transport.fetch_body_calls.len(), 1, "no refetch");
}

#[tokio::test]
async fn sync_all_skips_new_mail_prefetch_when_disabled() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account = api::add_account(input("A", "a@example.com"))
        .await
        .unwrap()
        .accounts[0]
        .id
        .clone();
    harness.factory.add_transport(
        account.clone(),
        new_mail_transport(vec![remote_message(1, "hello", "a@example.com")], vec![]),
    );
    api::save_settings(&api::Settings {
        prefetch_bodies: false,
        ..api::Settings::default()
    })
    .unwrap();

    api::sync_all().await.expect("sync succeeds");

    let transport = harness.factory.transport(&account).await.unwrap();
    assert!(
        transport.fetch_body_calls.is_empty(),
        "the toggle must suppress new-mail prefetch"
    );
}

#[tokio::test]
async fn sync_all_skips_prefetch_for_oversized_messages() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account = api::add_account(input("A", "a@example.com"))
        .await
        .unwrap()
        .accounts[0]
        .id
        .clone();
    let mut big = remote_message(1, "big", "a@example.com");
    big.header.size = 11 * 1024 * 1024;
    big.size = 11 * 1024 * 1024;
    harness.factory.add_transport(
        account.clone(),
        new_mail_transport(
            vec![big],
            vec![(Uid(1), b"Subject: big\r\n\r\nhuge body".to_vec())],
        ),
    );
    let mut events = api::subscribe();

    api::sync_all().await.expect("sync succeeds");

    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|e| matches!(e, CoreEvent::NewMail(_))),
        "an oversized message still notifies"
    );
    let transport = harness.factory.transport(&account).await.unwrap();
    assert!(
        transport.fetch_body_calls.is_empty(),
        "an oversized message is never downloaded"
    );
    let store = harness.open_store();
    let inbox = &store.folders(&account).unwrap()[0];
    let stored = store.messages(&inbox.id, 10, None).unwrap();
    assert_eq!(stored.len(), 1, "the message is still listed");
    assert!(store.body(&stored[0].id).unwrap().is_none());
}

#[tokio::test]
async fn sync_all_caps_new_mail_prefetch_at_ten() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account = api::add_account(input("A", "a@example.com"))
        .await
        .unwrap()
        .accounts[0]
        .id
        .clone();
    let messages = (1..=12)
        .map(|uid| remote_message(uid, &format!("mail {uid}"), "a@example.com"))
        .collect();
    let bodies = (1..=12)
        .map(|uid| {
            (
                Uid(uid),
                format!("Subject: mail {uid}\r\n\r\nbody {uid}").into_bytes(),
            )
        })
        .collect::<Vec<_>>();
    harness
        .factory
        .add_transport(account.clone(), new_mail_transport(messages, bodies));

    api::sync_all().await.expect("sync succeeds");

    let transport = harness.factory.transport(&account).await.unwrap();
    assert_eq!(
        transport.fetch_body_calls.len(),
        10,
        "a burst caps the downloads per pass"
    );
    let store = harness.open_store();
    let inbox = &store.folders(&account).unwrap()[0];
    let stored = store.messages(&inbox.id, 100, None).unwrap();
    assert_eq!(stored.len(), 12, "every message is still listed");
    let cached = stored
        .iter()
        .filter(|m| store.body(&m.id).unwrap().is_some())
        .count();
    assert_eq!(cached, 10, "exactly the capped set is warm");
}

#[tokio::test]
async fn sync_all_caps_downloads_not_summaries() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account = api::add_account(input("A", "a@example.com"))
        .await
        .unwrap()
        .accounts[0]
        .id
        .clone();
    // The three newest messages cannot be prefetched; the cap must still
    // reach ten actual downloads from the fetchable messages behind them.
    let messages = (1..=13)
        .map(|uid| {
            let mut message = remote_message(uid, &format!("mail {uid}"), "a@example.com");
            if uid <= 3 {
                message.header.size = 11 * 1024 * 1024;
                message.size = 11 * 1024 * 1024;
            }
            message
        })
        .collect();
    let bodies = (1..=13)
        .map(|uid| {
            (
                Uid(uid),
                format!("Subject: mail {uid}\r\n\r\nbody {uid}").into_bytes(),
            )
        })
        .collect::<Vec<_>>();
    harness
        .factory
        .add_transport(account.clone(), new_mail_transport(messages, bodies));

    api::sync_all().await.expect("sync succeeds");

    let transport = harness.factory.transport(&account).await.unwrap();
    let fetched = &transport.fetch_body_calls;
    assert_eq!(fetched.len(), 10, "ten downloads despite skipped summaries");
    assert!(
        fetched.iter().all(|(_, uid)| uid.0 > 3),
        "oversized messages are never downloaded"
    );
    let store = harness.open_store();
    let inbox = &store.folders(&account).unwrap()[0];
    let stored = store.messages(&inbox.id, 100, None).unwrap();
    assert_eq!(stored.len(), 13, "every message is still listed");
    assert_eq!(
        stored
            .iter()
            .filter(|m| store.body(&m.id).unwrap().is_some())
            .count(),
        10,
        "exactly ten bodies are warm"
    );
}

#[tokio::test]
async fn sync_all_prefetch_survives_unreadable_body() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account = api::add_account(input("A", "a@example.com"))
        .await
        .unwrap()
        .accounts[0]
        .id
        .clone();
    // No `bodies` entry: fetch_body returns empty bytes, which decode to no
    // readable text.
    harness.factory.add_transport(
        account.clone(),
        new_mail_transport(vec![remote_message(1, "odd", "a@example.com")], vec![]),
    );

    api::sync_all().await.expect("sync still succeeds");

    let store = harness.open_store();
    let inbox = &store.folders(&account).unwrap()[0];
    let stored = store.messages(&inbox.id, 10, None).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(
        store.body_state(&stored[0].id).unwrap(),
        Some("none".to_string()),
        "an unreadable body is recorded so prefetch never retries it"
    );
    assert!(store.body(&stored[0].id).unwrap().is_none());

    api::sync_all().await.expect("second sync");
    let transport = harness.factory.transport(&account).await.unwrap();
    assert_eq!(
        transport.fetch_body_calls.len(),
        1,
        "the unreadable body is not refetched"
    );
}

#[tokio::test]
async fn sync_all_emits_new_mail_before_prefetch() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account = api::add_account(input("A", "a@example.com"))
        .await
        .unwrap()
        .accounts[0]
        .id
        .clone();
    harness.factory.add_transport(
        account.clone(),
        new_mail_transport(
            vec![remote_message(1, "hello", "a@example.com")],
            vec![(Uid(1), b"Subject: hello\r\n\r\nwarm body".to_vec())],
        ),
    );
    // Park every body fetch the pass attempts: zero permits.
    let pause = Arc::new(Semaphore::new(0));
    let mut transport = harness.factory.transport(&account).await.unwrap();
    transport.fetch_body_pause = Some(pause.clone());
    harness.factory.add_transport(account.clone(), transport);

    let mut events = api::subscribe();
    let sync = tokio::spawn(async { api::sync_all().await });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let notified = loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "NewMail never arrived while the body download was parked"
        );
        if std::iter::from_fn(|| events.try_recv().ok()).any(|e| matches!(e, CoreEvent::NewMail(_)))
        {
            break true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert!(
        notified,
        "the notification fired before the download finished"
    );

    // The mail phase is over: the spinner must clear even though the body
    // download is still parked, so new mail is visible without a busy UI.
    let idle = loop {
        if api::snapshot().status == SyncStatus::Idle {
            break true;
        }
        if tokio::time::Instant::now() >= deadline {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert!(idle, "sync status stayed busy through the prefetch");

    // Release the parked fetch; the pass then completes with the body cached.
    pause.add_permits(1);
    sync.await.unwrap().expect("sync succeeds");
    let transport = harness.factory.transport(&account).await.unwrap();
    assert_eq!(
        transport.fetch_body_calls,
        vec![("INBOX".to_string(), Uid(1))],
        "the prefetch still ran"
    );
}

#[tokio::test]
async fn prefetch_opens_one_session_for_the_whole_account_batch() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account_id = api::add_account(input("A", "a@example.com"))
        .await
        .unwrap()
        .accounts[0]
        .id
        .clone();

    let store = harness.open_store();
    let inbox = folder("inbox", &account_id, "INBOX", FolderKind::Inbox, 0);
    store.upsert_folder(&inbox).unwrap();
    // Five independent conversations are all candidates in one prefetch pass.
    let mut bodies = HashMap::new();
    for uid in 1..=5u32 {
        let mut message = stored_message(&inbox, uid);
        message.id = MessageId(format!("inbox-message-{uid}"));
        message.thread_id = ThreadId(format!("thread-{uid}"));
        store.upsert_message(&message).unwrap();
        bodies.insert(
            Uid(uid),
            format!("Subject: {uid}\r\n\r\nbody {uid}").into_bytes(),
        );
    }
    harness.factory.add_transport(
        account_id.clone(),
        FakeTransport {
            folders: vec![RemoteFolder {
                name: "INBOX".to_string(),
                delimiter: Some("/".to_string()),
                kind: FolderKind::Inbox,
                selectable: true,
            }],
            bodies: HashMap::from([("INBOX".to_string(), bodies)]),
            ..FakeTransport::default()
        },
    );

    api::prefetch_bodies().await;

    let transport = harness.factory.transport(&account_id).await.unwrap();
    assert_eq!(
        transport.fetch_body_calls.len(),
        5,
        "every candidate is still fetched exactly once"
    );
    assert_eq!(
        harness.factory.imap_open_count(&account_id),
        1,
        "prefetch must open one authenticated session for the whole batch, \
         not one per candidate; got {} opens",
        harness.factory.imap_open_count(&account_id)
    );
}

#[tokio::test]
async fn prefetch_gives_up_quietly_without_a_transport() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account = api::add_account(input("A", "a@example.com"))
        .await
        .unwrap()
        .accounts[0]
        .id
        .clone();
    let store = harness.open_store();
    let inbox = folder("inbox", &account, "INBOX", FolderKind::Inbox, 0);
    store.upsert_folder(&inbox).unwrap();
    seed_conversation(&store, &inbox, 1, 1, "A", "thread-a");
    let before = api::snapshot();
    api::prefetch_bodies().await;
    let mut after = api::snapshot();
    after.revision = before.revision;
    assert_eq!(after, before);
}

#[tokio::test]
async fn delayed_mutation_of_a_does_not_cancel_a_newer_open_of_b() {
    let _guard = TEST_LOCK.lock().await;
    for action in ["archive", "trash", "move"] {
        let harness = Harness::new();
        let account = seed_prefetch(&harness, b"Subject: A\r\n\r\nalpha").await;
        let store = harness.open_store();
        let inbox = store.folders(&account).unwrap().remove(0);
        seed_conversation(&store, &inbox, 2, 2, "B", "thread-b");
        let dest = folder(
            "dest",
            &account,
            "Destination",
            if action == "trash" {
                FolderKind::Trash
            } else {
                FolderKind::Archive
            },
            0,
        );
        store.upsert_folder(&dest).unwrap();
        let started = Arc::new(Semaphore::new(0));
        let pause = Arc::new(Semaphore::new(0));
        let mut transport = harness.factory.transport(&account).await.unwrap();
        transport.capabilities_started = Some(started.clone());
        transport.capabilities_pause = Some(pause.clone());
        harness.factory.add_transport(account.clone(), transport);
        let mutation = tokio::spawn(async move {
            let a = ThreadId("thread-a".into());
            match action {
                "archive" => api::archive_thread(&a).await,
                "trash" => api::trash_thread(&a).await,
                _ => api::move_thread(&a, &dest.id).await,
            }
        });
        let _ = started.acquire().await.unwrap();
        // Independent IMAP session for the newer open, as in production.
        let body_started = Arc::new(Semaphore::new(0));
        let body_pause = Arc::new(Semaphore::new(0));
        harness.factory.add_transport(
            account,
            FakeTransport {
                // The mutation session is opened from this replacement, so it
                // must advertise the Archive/Trash destinations the adapter
                // resolves by listing folders.
                folders: vec![
                    RemoteFolder {
                        name: "INBOX".to_string(),
                        delimiter: Some("/".to_string()),
                        kind: FolderKind::Inbox,
                        selectable: true,
                    },
                    RemoteFolder {
                        name: "Archive".to_string(),
                        delimiter: Some("/".to_string()),
                        kind: FolderKind::Archive,
                        selectable: true,
                    },
                    RemoteFolder {
                        name: "Trash".to_string(),
                        delimiter: Some("/".to_string()),
                        kind: FolderKind::Trash,
                        selectable: true,
                    },
                ],
                bodies: HashMap::from([(
                    "INBOX".into(),
                    HashMap::from([(Uid(2), b"Subject: B\r\n\r\nbravo".to_vec())]),
                )]),
                fetch_body_started: Some(body_started.clone()),
                fetch_body_pause: Some(body_pause.clone()),
                ..FakeTransport::default()
            },
        );
        let open =
            tokio::spawn(async { api::open_conversation(&ThreadId("thread-b".into())).await });
        let _ = body_started.acquire().await.unwrap();
        pause.add_permits(1);
        // Move follows removal with a destination sync. The fake shares B's
        // session, so observe the removal, then release B before awaiting it.
        // The optimistic removal drops the folder *membership*; the content row
        // (and its body) is deliberately preserved.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !store
                .message_memberships(&MessageId("inbox-message-1".into()))
                .unwrap()
                .is_empty()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let during = api::snapshot().selected_conversation;
        body_pause.add_permits(1);
        mutation.await.unwrap().unwrap();
        let resolved = open.await.unwrap().unwrap();
        assert_eq!(
            during.as_ref().map(|d| &d.thread_id),
            Some(&ThreadId("thread-b".into())),
            "{action} must preserve the newer loading reader"
        );
        assert!(matches!(
            resolved.selected_conversation.unwrap().messages[0].body,
            Some(MessageBody::Document(_))
        ));
    }
}

#[tokio::test]
async fn a_slow_open_does_not_overwrite_a_newer_one() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let store = harness.open_store();
    let mut pending = Vec::new();
    // Three overlapping taps, resolved in reverse order.
    for name in ["a", "b", "c"] {
        let snapshot = api::add_account(input(name, &format!("{name}@example.com")))
            .await
            .unwrap();
        let account = snapshot
            .accounts
            .iter()
            .find(|a| a.email == format!("{name}@example.com"))
            .unwrap()
            .id
            .clone();
        let inbox = folder(
            &format!("{name}-inbox"),
            &account,
            "INBOX",
            FolderKind::Inbox,
            0,
        );
        store.upsert_folder(&inbox).unwrap();
        seed_conversation(&store, &inbox, 1, 1, name, &format!("thread-{name}"));
        let started = Arc::new(Semaphore::new(0));
        let pause = Arc::new(Semaphore::new(0));
        harness.factory.add_transport(
            account,
            FakeTransport {
                bodies: HashMap::from([(
                    "INBOX".into(),
                    HashMap::from([(
                        Uid(1),
                        format!("Subject: {name}\r\n\r\nbody {name}").into_bytes(),
                    )]),
                )]),
                fetch_body_started: Some(started.clone()),
                fetch_body_pause: Some(pause.clone()),
                ..FakeTransport::default()
            },
        );
        let thread = ThreadId(format!("thread-{name}"));
        let open = tokio::spawn(async move { api::open_conversation(&thread).await });
        let _ = started.acquire().await.unwrap();
        pending.push((pause, open));
    }
    for (pause, open) in pending.into_iter().rev() {
        pause.add_permits(1);
        let result = open.await.unwrap().unwrap();
        assert_eq!(
            result.selected_conversation.unwrap().thread_id,
            ThreadId("thread-c".into())
        );
    }
    for name in ["a", "b", "c"] {
        assert!(
            store
                .body(&MessageId(format!("{name}-inbox-message-1")))
                .unwrap()
                .is_some()
        );
    }
}

#[tokio::test]
async fn leaving_invalidates_an_in_flight_open() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let account = api::add_account(input("A", "a@example.com"))
        .await
        .unwrap()
        .accounts[0]
        .id
        .clone();
    let store = harness.open_store();
    let inbox = folder("inbox", &account, "INBOX", FolderKind::Inbox, 0);
    store.upsert_folder(&inbox).unwrap();
    seed_conversation(&store, &inbox, 1, 1, "A", "thread-a");
    let started = Arc::new(Semaphore::new(0));
    let pause = Arc::new(Semaphore::new(0));
    harness.factory.add_transport(
        account,
        FakeTransport {
            bodies: HashMap::from([(
                "INBOX".into(),
                HashMap::from([(Uid(1), b"Subject: A\r\n\r\nalpha".to_vec())]),
            )]),
            fetch_body_started: Some(started.clone()),
            fetch_body_pause: Some(pause.clone()),
            ..FakeTransport::default()
        },
    );
    let open = tokio::spawn(async { api::open_conversation(&ThreadId("thread-a".into())).await });
    let _ = started.acquire().await.unwrap();
    api::select_unified().await.unwrap();
    pause.add_permits(1);
    let result = open.await.unwrap().unwrap();
    assert!(
        result.selected_conversation.is_none(),
        "a stale open must not resurrect selection"
    );
    assert!(
        store
            .body(&MessageId("inbox-message-1".into()))
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn open_conversation_shows_loading_before_the_body_arrives() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .unwrap();
    let account_id = added.accounts[0].id.clone();
    let store = harness.open_store();
    let inbox = folder("inbox", &account_id, "INBOX", FolderKind::Inbox, 0);
    store.upsert_folder(&inbox).unwrap();
    seed_conversation(&store, &inbox, 1, 1, "Loading", "thread-loading");
    let started = Arc::new(Semaphore::new(0));
    let pause = Arc::new(Semaphore::new(0));
    harness.factory.add_transport(
        account_id,
        FakeTransport {
            bodies: HashMap::from([(
                "INBOX".into(),
                HashMap::from([(
                    Uid(1),
                    b"Content-Type: text/plain\r\n\r\nhello body\r\n".to_vec(),
                )]),
            )]),
            fetch_body_started: Some(started.clone()),
            fetch_body_pause: Some(pause.clone()),
            ..FakeTransport::default()
        },
    );
    let open =
        tokio::spawn(async { api::open_conversation(&ThreadId("thread-loading".into())).await });
    let _ = started.acquire().await.unwrap();
    let body = api::snapshot()
        .selected_conversation
        .and_then(|d| d.messages.into_iter().next())
        .and_then(|m| m.body);
    // Release before asserting so a failing test leaves no blocked transport.
    pause.add_permits(1);
    let resolved = open.await.unwrap().unwrap();
    assert_eq!(body, Some(MessageBody::Loading));
    assert!(matches!(
        resolved.selected_conversation.unwrap().messages[0].body,
        Some(MessageBody::Document(_))
    ));
}

#[tokio::test]
async fn open_conversation_fetches_and_caches_the_latest_body() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();

    let store = harness.open_store();
    let inbox = folder("inbox", &account_id, "INBOX", FolderKind::Inbox, 0);
    store.upsert_folder(&inbox).unwrap();
    let mut message = stored_message(&inbox, 1);
    message.thread_id = ThreadId("thread-body".to_string());
    store.upsert_message(&message).unwrap();

    let raw = b"From: sender@example.com\r\nTo: me@example.com\r\nSubject: Hello\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<html><body><p>Hello <b>world</b></p></body></html>\r\n"
        .to_vec();
    let transport = FakeTransport {
        folders: vec![RemoteFolder {
            name: "INBOX".to_string(),
            delimiter: Some("/".to_string()),
            kind: FolderKind::Inbox,
            selectable: true,
        }],
        states: HashMap::from([(
            "INBOX".to_string(),
            FolderState {
                uidvalidity: 1,
                uidnext: 2,
                exists: 1,
                highest_modseq: None,
            },
        )]),
        bodies: HashMap::from([("INBOX".to_string(), HashMap::from([(Uid(1), raw)]))]),
        ..FakeTransport::default()
    };
    harness.factory.add_transport(account_id.clone(), transport);

    let snapshot = api::open_conversation(&ThreadId("thread-body".to_string()))
        .await
        .expect("open conversation");
    let detail = snapshot
        .selected_conversation
        .as_ref()
        .expect("selected conversation");
    assert_eq!(detail.messages.len(), 1);
    let body = detail.messages[0].body.as_ref().expect("body present");
    let MessageBody::Document(doc) = body else {
        panic!("expected a parsed document, got {body:?}");
    };
    assert!(!doc.is_empty());
    assert!(mail_doc_text(doc).contains("Hello"));

    // The body was fetched exactly once and then cached.
    let first = harness
        .factory
        .transport(&account_id)
        .await
        .expect("shared transport");
    assert_eq!(first.fetch_body_calls.len(), 1);

    // Reopening uses the cache and never hits the network again.
    let reopened = api::open_conversation(&ThreadId("thread-body".to_string()))
        .await
        .expect("reopen conversation");
    assert!(matches!(
        reopened.selected_conversation.unwrap().messages[0].body,
        Some(MessageBody::Document(_))
    ));
    let second = harness
        .factory
        .transport(&account_id)
        .await
        .expect("shared transport");
    assert_eq!(
        second.fetch_body_calls.len(),
        1,
        "second open must read the cached body"
    );
}

#[tokio::test]
async fn large_message_reads_text_sections_without_downloading_attachments() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();

    let store = harness.open_store();
    let inbox = folder("inbox", &account_id, "INBOX", FolderKind::Inbox, 0);
    store.upsert_folder(&inbox).unwrap();
    let mut message = stored_message(&inbox, 1);
    message.thread_id = ThreadId("thread-huge".to_string());
    message.header.size = 20 * 1024 * 1024; // 20 MiB of attachment
    store.upsert_message(&message).unwrap();

    let leaf =
        |section: &str, mime: &str, disposition: Option<&str>, name: Option<&str>, octets| {
            MimeLeaf {
                section: section.to_string(),
                mime_type: mime.to_string(),
                disposition: disposition.map(str::to_string),
                filename: name.map(str::to_string),
                content_id: None,
                octets,
            }
        };
    let mut transport = inbox_transport(vec![remote_message(1, "huge", "sender@example.com")]);
    transport.structures.insert(
        "INBOX".to_string(),
        HashMap::from([(
            Uid(1),
            MessageStructure {
                size: 20 * 1024 * 1024,
                multipart: true,
                leaves: vec![
                    leaf("1", "text/plain", None, None, 32),
                    leaf(
                        "2",
                        "video/mp4",
                        Some("attachment"),
                        Some("holiday.mp4"),
                        20_000_000,
                    ),
                ],
            },
        )]),
    );
    transport.sections.insert(
        "INBOX".to_string(),
        HashMap::from([
            (
                (Uid(1), "1".to_string()),
                b"Content-Type: text/plain; charset=utf-8\r\n\r\nSee the video attached.".to_vec(),
            ),
            (
                (Uid(1), "2".to_string()),
                b"Content-Type: video/mp4\r\nContent-Transfer-Encoding: base64\r\n\r\nAAEC"
                    .to_vec(),
            ),
        ]),
    );
    harness.factory.add_transport(account_id.clone(), transport);

    let snapshot = api::open_conversation(&ThreadId("thread-huge".to_string()))
        .await
        .expect("open conversation");
    let detail = snapshot
        .selected_conversation
        .as_ref()
        .expect("selected conversation");
    let Some(MessageBody::Document(document)) = &detail.messages[0].body else {
        panic!(
            "expected a readable body, got {:?}",
            detail.messages[0].body
        );
    };
    assert!(mail_doc_text(document).contains("See the video attached."));

    let transport = harness
        .factory
        .transport(&account_id)
        .await
        .expect("shared transport");
    assert!(
        transport.fetch_body_calls.is_empty(),
        "the whole message is never downloaded"
    );
    assert_eq!(
        transport.fetch_sections_calls,
        vec![("INBOX".to_string(), Uid(1), vec!["1".to_string()])],
        "only the text section is fetched"
    );
    let attachments = harness
        .open_store()
        .attachments(&detail.messages[0].id)
        .unwrap();
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].filename, "holiday.mp4");
}

/// Flatten a document to its visible text, for body assertions in API tests.
fn mail_doc_text(doc: &MailDocument) -> String {
    fn render_blocks(blocks: &[Block], out: &mut String) {
        for block in blocks {
            match block {
                Block::Paragraph(inlines)
                | Block::Heading {
                    content: inlines, ..
                } => {
                    render_inlines(inlines, out);
                }
                Block::List { items, .. } => {
                    for item in items {
                        render_blocks(item, out);
                    }
                }
                Block::Quote(inner) => render_blocks(inner, out),
                Block::Pre(text) => out.push_str(text),
                Block::Table(rows) => {
                    for row in rows {
                        for cell in row {
                            render_inlines(cell, out);
                        }
                    }
                }
                Block::Rule | Block::Image { .. } => {}
            }
        }
    }
    fn render_inlines(inlines: &[Inline], out: &mut String) {
        for inline in inlines {
            match inline {
                Inline::Text { text, .. } => out.push_str(text),
                Inline::Link { content, .. } => render_inlines(content, out),
                Inline::Image { .. } => {}
            }
        }
    }
    let mut out = String::new();
    render_blocks(&doc.blocks, &mut out);
    out
}

fn assert_send<T: Send>(_: T) {}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn api_sync_futures_are_send() {
    assert_send(api::sync_all());
    let id = AccountId("account".to_string());
    assert_send(api::sync_account(&id));
    let folder = FolderId("folder".to_string());
    assert_send(api::load_older(&folder));
    assert_send(api::load_older_unified());
    assert_send(api::select_folder(&folder));
    assert_send(api::select_unified());
}

#[test]
fn store_is_send_and_sync() {
    assert_send_sync::<Store>();
}

fn assert_no_secret_in_dir(dir: &std::path::Path, needle: &[u8]) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|error| {
        panic!("read data dir {}: {error}", dir.display());
    });
    for entry in entries {
        let entry = entry.expect("data dir entry");
        let path = entry.path();
        if path.is_dir() {
            assert_no_secret_in_dir(&path, needle);
        } else if let Ok(bytes) = std::fs::read(&path) {
            assert!(
                !contains_bytes(&bytes, needle),
                "password leaked into {}",
                path.display()
            );
        }
    }
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[tokio::test]
async fn backfill_result_is_discarded_when_selection_changes() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();

    let store = harness.open_store();
    let inbox = Folder {
        id: FolderId("inbox".to_string()),
        account_id: account_id.clone(),
        name: "INBOX".to_string(),
        delimiter: Some("/".to_string()),
        kind: FolderKind::Inbox,
        unread: 0,
        total: 400,
        uidvalidity: Some(1),
        uidnext: Some(401),
    };
    store.upsert_folder(&inbox).unwrap();
    for uid in 101..=400 {
        store.upsert_message(&stored_message(&inbox, uid)).unwrap();
    }

    let archive = Folder {
        id: FolderId("archive".to_string()),
        account_id: account_id.clone(),
        name: "Archive".to_string(),
        delimiter: Some("/".to_string()),
        kind: FolderKind::Archive,
        unread: 0,
        total: 350,
        uidvalidity: Some(1),
        uidnext: Some(351),
    };
    store.upsert_folder(&archive).unwrap();
    for uid in 1..=350 {
        let mut message = stored_message(&archive, uid);
        message.id = MessageId(format!("archive-message-{uid}"));
        message.thread_id = ThreadId(format!("archive-thread-{uid}"));
        store.upsert_message(&message).unwrap();
    }

    let started = Arc::new(Semaphore::new(0));
    let pause = Arc::new(Semaphore::new(0));
    let messages = (1..=400)
        .map(|uid| remote_message(uid, &format!("Subject {uid}"), "sender@example.com"))
        .collect();
    let mut transport = inbox_transport(messages);
    transport.fetch_headers_started = Some(started.clone());
    transport.fetch_headers_pause = Some(pause.clone());
    harness.factory.add_transport(account_id, transport);

    let inbox_snapshot = api::select_folder(&inbox.id).await.expect("select inbox");
    assert_eq!(inbox_snapshot.conversations.len(), 300);
    assert!(inbox_snapshot.has_more);

    let folder = inbox.id.clone();
    let loading = tokio::spawn(async move { api::load_older(&folder).await });

    // Wait until the backfill is inside the network fetch, then switch folders.
    let permit = started.acquire().await.unwrap();
    drop(permit);
    let archive_snapshot = api::select_folder(&archive.id)
        .await
        .expect("select archive");
    assert_eq!(archive_snapshot.selected_folder.as_ref(), Some(&archive.id));
    assert_eq!(archive_snapshot.conversations.len(), 300);
    assert!(archive_snapshot.has_more);

    // Let the original backfill finish; its paging state must not leak into
    // the newly selected folder.
    pause.add_permits(1);
    loading.await.unwrap().expect("backfill completes");

    let snapshot = api::snapshot();
    assert_eq!(snapshot.selected_folder.as_ref(), Some(&archive.id));
    assert_eq!(snapshot.conversations.len(), 300);
    assert!(snapshot.has_more);
}

#[tokio::test]
async fn load_older_holds_the_account_gate_against_a_mutation() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();

    let store = harness.open_store();
    let inbox = Folder {
        id: FolderId("inbox".to_string()),
        account_id: account_id.clone(),
        name: "INBOX".to_string(),
        delimiter: Some("/".to_string()),
        kind: FolderKind::Inbox,
        unread: 0,
        total: 400,
        uidvalidity: Some(1),
        uidnext: Some(401),
    };
    store.upsert_folder(&inbox).unwrap();
    // One cached, unseen message at UID 400: `load_older` finds the cache
    // exhausted and backfills headers below it.
    store.upsert_message(&stored_message(&inbox, 400)).unwrap();

    let started = Arc::new(Semaphore::new(0));
    let pause = Arc::new(Semaphore::new(0));
    let mut transport = inbox_transport(
        (1..=400)
            .map(|uid| remote_message(uid, &format!("Subject {uid}"), "sender@example.com"))
            .collect(),
    );
    transport.fetch_headers_started = Some(started.clone());
    transport.fetch_headers_pause = Some(pause.clone());
    harness.factory.add_transport(account_id.clone(), transport);

    let folder = inbox.id.clone();
    let loading = tokio::spawn(async move { api::load_older(&folder).await });
    // Wait until the gated backfill is inside its remote header fetch.
    let permit = started.acquire().await.unwrap();
    drop(permit);

    // Give the mutation its own connection (registered after the backfill
    // opened the paused one) so its session is not serialized behind the
    // paused fetch by the fake's shared transport mutex. Its capability probe
    // is the first network work a mutation does once it holds the account gate.
    let caps_started = Arc::new(Semaphore::new(0));
    let mut mutation_transport = inbox_transport(Vec::new());
    mutation_transport.capabilities_started = Some(caps_started.clone());
    harness
        .factory
        .add_transport(account_id.clone(), mutation_transport);

    // A mutation of the same account must wait behind the account gate, so it
    // must not even reach its capability probe while the backfill holds it.
    let thread = ThreadId("thread-400".into());
    let mutating = tokio::spawn(async move { api::set_read(&thread, true).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(250), caps_started.acquire())
            .await
            .is_err(),
        "a mutation must not reach the network while load_older holds the account gate"
    );

    // Release the backfill; the mutation should then reach its probe and finish.
    pause.add_permits(1);
    loading.await.unwrap().expect("backfill completes");
    let _ = tokio::time::timeout(Duration::from_secs(5), caps_started.acquire())
        .await
        .expect("the mutation reaches the network once the gate is free");
    mutating
        .await
        .expect("mutation task joins")
        .expect("set_read");
}

#[tokio::test]
async fn sync_finish_clears_stale_server_more() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();

    let messages: Vec<_> = (1..=500)
        .map(|uid| remote_message(uid, &format!("Subject {uid}"), "sender@example.com"))
        .collect();
    harness
        .factory
        .add_transport(account_id.clone(), inbox_transport(messages.clone()));

    let snapshot = api::sync_all().await.expect("initial sync");
    let inbox = snapshot
        .sections
        .first()
        .and_then(|section| section.folders.first())
        .map(|folder| folder.id.clone())
        .expect("synced inbox");
    let snapshot = api::select_folder(&inbox).await.expect("select inbox");
    assert_eq!(snapshot.conversations.len(), 300);
    let snapshot = api::load_older(&inbox).await.expect("backfill");
    assert!(snapshot.has_more, "the server still has older mail");

    // The next sync reports a smaller total and no new UIDs. The old backfill
    // probe must not keep claiming there is more mail.
    let mut second = inbox_transport(messages);
    second.states.get_mut("INBOX").expect("inbox state").exists = 400;
    harness.factory.add_transport(account_id, second);

    let snapshot = api::sync_all().await.expect("second sync");
    assert_eq!(snapshot.selected_folder.as_ref(), Some(&inbox));
    assert_eq!(snapshot.conversations.len(), 400);
    assert!(!snapshot.has_more, "finish_sync must clear server_more");
}

#[tokio::test]
async fn opening_an_other_folder_syncs_it_when_no_cache_exists() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();

    let transport = FakeTransport {
        folders: vec![
            RemoteFolder {
                name: "INBOX".to_string(),
                delimiter: Some("/".to_string()),
                kind: FolderKind::Inbox,
                selectable: true,
            },
            RemoteFolder {
                name: "Work".to_string(),
                delimiter: Some("/".to_string()),
                kind: FolderKind::Other,
                selectable: true,
            },
        ],
        messages: HashMap::from([
            (
                "INBOX".to_string(),
                vec![remote_message(1, "Inbox mail", "a@example.com")],
            ),
            (
                "Work".to_string(),
                vec![remote_message(1, "Label mail", "b@example.com")],
            ),
        ]),
        states: HashMap::from([
            (
                "INBOX".to_string(),
                FolderState {
                    uidvalidity: 1,
                    uidnext: 2,
                    exists: 1,
                    highest_modseq: None,
                },
            ),
            (
                "Work".to_string(),
                FolderState {
                    uidvalidity: 1,
                    uidnext: 2,
                    exists: 1,
                    highest_modseq: None,
                },
            ),
        ]),
        ..FakeTransport::default()
    };
    harness.factory.add_transport(account_id, transport);

    api::sync_all().await.expect("initial sync");
    let work = api::snapshot()
        .sections
        .first()
        .and_then(|section| {
            section
                .folders
                .iter()
                .find(|folder| folder.kind == FolderKind::Other)
        })
        .map(|folder| folder.id.clone())
        .expect("the label folder must be listed");

    // The account sync skips Other folders, so nothing is cached before open.
    assert!(
        harness
            .open_store()
            .messages(&work, 10, None)
            .unwrap()
            .is_empty()
    );

    let snapshot = api::select_folder(&work).await.expect("open label");
    assert_eq!(snapshot.selected_folder.as_ref(), Some(&work));
    assert_eq!(snapshot.conversations.len(), 1);
    assert_eq!(snapshot.conversations[0].subject, "Label mail");
}

#[tokio::test]
async fn earlier_messages_carry_their_cached_bodies() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();

    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = added.accounts[0].id.clone();

    let store = harness.open_store();
    let inbox = folder("inbox", &account_id, "INBOX", FolderKind::Inbox, 0);
    store.upsert_folder(&inbox).unwrap();
    let mut older = stored_message(&inbox, 1);
    older.thread_id = ThreadId("thread-two".to_string());
    older.header.date = 1;
    store.upsert_message(&older).unwrap();
    let mut newer = stored_message(&inbox, 2);
    newer.thread_id = ThreadId("thread-two".to_string());
    newer.header.date = 2;
    store.upsert_message(&newer).unwrap();
    store
        .upsert_body(
            &older.id,
            &Body {
                plain_text: Some("the earlier body".to_string()),
                html: None,
                fetched_at: 1,
            },
        )
        .unwrap();
    store
        .upsert_body(
            &newer.id,
            &Body {
                plain_text: Some("the newest body".to_string()),
                html: None,
                fetched_at: 2,
            },
        )
        .unwrap();

    let snapshot = api::open_conversation(&ThreadId("thread-two".to_string()))
        .await
        .expect("open conversation");
    let detail = snapshot.selected_conversation.expect("detail");
    assert_eq!(detail.messages.len(), 2);

    // Newest first; both carry a body so "Earlier messages" is not names only.
    assert!(detail.messages[0].body.is_some());
    assert!(
        detail.messages[1].body.is_some(),
        "the earlier message must expose its cached body"
    );
}

// --- Portable configuration: the document is the source of truth. ---

fn seeded_account(id: &str, label: &str) -> pige_core::Account {
    pige_core::Account {
        id: AccountId(id.to_string()),
        label: label.to_string(),
        email: format!("{id}@example.com"),
        display_name: label.to_string(),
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
            auth: pige_core::AuthKind::Password,
        },
        contact_sources: Vec::new(),
        sort_order: 0,
        color: None,
    }
}

fn test_config(dir: &TempDir) -> Config {
    let credentials = Arc::new(FakeCredentials::new());
    let transport: Arc<dyn pige_core::platform::TransportFactory> =
        Arc::new(FakeTransportFactory::new());
    Config {
        data_dir: dir.path().join("data"),
        cache_dir: dir.path().join("cache"),
        config_dir: dir.path().join("config"),
        credentials: credentials.clone(),
        notifier: Arc::new(FakeNotifier::new()),
        opener: Arc::new(FakeOpener::new()),
        providers: Arc::new(pige_core::providers::imap::imap_registry(
            transport.clone(),
            credentials.clone(),
        )),
        transport,
        backups: Arc::new(pige_core::platform::fake::FakeBackupStore::new()),
        auth: None,
    }
}

fn seed_sqlite_account(dir: &TempDir, id: &str, label: &str) {
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let store = Store::open(data_dir.join(DB_FILE_NAME)).unwrap();
    store.migrate().unwrap();
    store.upsert_account(&seeded_account(id, label)).unwrap();
}

#[tokio::test]
async fn first_run_migrates_sqlite_accounts_into_pige_json() {
    let _guard = TEST_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    seed_sqlite_account(&dir, "acct", "Personal");
    {
        let store = Store::open(dir.path().join("data").join(DB_FILE_NAME)).unwrap();
        store
            .set_meta("settings", r#"{"notifications":false}"#)
            .unwrap();
    }

    api::reset_for_tests();
    api::init(test_config(&dir)).unwrap();

    let path = pige_core::config::document_path(&dir.path().join("config"));
    let doc = pige_core::config::load(&path)
        .unwrap()
        .expect("document written on first run");
    assert_eq!(doc.accounts.len(), 1);
    assert_eq!(doc.accounts[0].label, "Personal");
    assert!(!doc.settings.notifications);
}

#[tokio::test]
async fn a_present_document_is_authoritative_over_sqlite() {
    let _guard = TEST_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    seed_sqlite_account(&dir, "sqlite", "From SQLite");
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let mut doc = pige_core::config::ConfigDocument::default();
    doc.accounts
        .push(seeded_account("document", "From Document"));
    pige_core::config::save(&pige_core::config::document_path(&config_dir), &doc).unwrap();

    api::reset_for_tests();
    api::init(test_config(&dir)).unwrap();
    let labels: Vec<String> = api::snapshot()
        .accounts
        .into_iter()
        .map(|account| account.label)
        .collect();
    assert_eq!(labels, vec!["From Document".to_string()]);
}

#[tokio::test]
async fn corrupt_document_is_quarantined_and_recovered() {
    let _guard = TEST_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    seed_sqlite_account(&dir, "recovered", "Recovered");
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let path = pige_core::config::document_path(&config_dir);
    std::fs::write(&path, b"{ not json").unwrap();

    api::reset_for_tests();
    api::init(test_config(&dir)).unwrap();
    assert!(std::path::PathBuf::from(format!("{}.corrupt", path.display())).exists());
    let labels: Vec<String> = api::snapshot()
        .accounts
        .into_iter()
        .map(|account| account.label)
        .collect();
    assert_eq!(labels, vec!["Recovered".to_string()]);
}

#[tokio::test]
async fn renaming_an_account_keeps_its_cached_mail() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let snapshot = api::add_account(input("Personal", "ada@example.com"))
        .await
        .expect("add account");
    let account_id = snapshot.accounts[0].id.clone();

    let inbox = folder("inbox-1", &account_id, "INBOX", FolderKind::Inbox, 1);
    {
        let store = harness.open_store();
        store.upsert_folder(&inbox).unwrap();
        store.upsert_message(&stored_message(&inbox, 1)).unwrap();
    }

    api::rename_account(&account_id, "Renamed")
        .await
        .expect("rename");

    let store = harness.open_store();
    assert_eq!(store.messages(&inbox.id, 10, None).unwrap().len(), 1);
    let labels: Vec<String> = store
        .accounts()
        .unwrap()
        .into_iter()
        .map(|account| account.label)
        .collect();
    assert_eq!(labels, vec!["Renamed".to_string()]);
}

#[tokio::test]
async fn a_failed_document_write_leaves_memory_unchanged() {
    let _guard = TEST_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    seed_sqlite_account(&dir, "acct", "Original");
    // `config` is a regular file, so the document can be neither read nor
    // written; the rename must fail without changing what the app shows.
    std::fs::write(dir.path().join("config"), b"not a directory").unwrap();

    api::reset_for_tests();
    api::init(test_config(&dir)).unwrap();
    let before: Vec<String> = api::snapshot()
        .accounts
        .into_iter()
        .map(|account| account.label)
        .collect();
    assert_eq!(before, vec!["Original".to_string()]);

    let result = api::rename_account(&AccountId("acct".to_string()), "Changed").await;
    assert!(result.is_err());

    let after: Vec<String> = api::snapshot()
        .accounts
        .into_iter()
        .map(|account| account.label)
        .collect();
    assert_eq!(after, vec!["Original".to_string()]);
}

#[tokio::test]
async fn settings_persist_in_the_document_not_the_meta_table() {
    let _guard = TEST_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    api::reset_for_tests();
    api::init(test_config(&dir)).unwrap();

    let mut settings = api::settings();
    settings.notifications = false;
    settings.sync_minutes = 30;
    api::save_settings(&settings).unwrap();

    let path = pige_core::config::document_path(&dir.path().join("config"));
    let doc = pige_core::config::load(&path).unwrap().unwrap();
    assert!(!doc.settings.notifications);
    assert_eq!(doc.settings.sync_minutes, 30);

    api::reset_for_tests();
    api::init(test_config(&dir)).unwrap();
    let loaded = api::settings();
    assert!(!loaded.notifications);
    assert_eq!(loaded.sync_minutes, 30);

    // The API clamps before writing, so an out-of-range value never reaches
    // the document.
    let mut huge = api::settings();
    huge.sync_minutes = 999;
    api::save_settings(&huge).unwrap();
    assert_eq!(api::settings().sync_minutes, 60);
}

#[tokio::test]
async fn backup_writes_a_dated_file_without_passwords() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    api::add_account(input("Personal", "ada@example.com"))
        .await
        .unwrap();

    let name = api::backup_config().await.expect("backup");
    assert!(name.starts_with("pige-backup-"), "{name}");
    assert!(name.ends_with(".json"), "{name}");

    let text = String::from_utf8(harness.backups.read(&name).unwrap()).unwrap();
    assert!(text.contains("ada@example.com"));
    assert!(
        !text.contains("secret-Personal"),
        "a backup must never contain a password"
    );
}

#[tokio::test]
async fn list_backups_is_newest_first() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    harness
        .backups
        .write("pige-backup-2026-10-20-090000.json", b"a")
        .unwrap();
    harness
        .backups
        .write("pige-backup-2026-10-21-140530.json", b"b")
        .unwrap();

    assert_eq!(
        api::list_backups().await.unwrap(),
        vec![
            "pige-backup-2026-10-21-140530.json".to_string(),
            "pige-backup-2026-10-20-090000.json".to_string(),
        ]
    );
}

#[tokio::test]
async fn backup_reports_when_downloads_is_unavailable() {
    let _guard = TEST_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    let mut config = test_config(&dir);
    config.backups = Arc::new(pige_core::platform::fake::FakeBackupStore::without_downloads());
    api::reset_for_tests();
    api::init(config).unwrap();

    assert!(api::backup_config().await.is_err());
}

fn backup_document(accounts: Vec<pige_core::Account>, notifications: bool) -> Vec<u8> {
    let doc = pige_core::config::ConfigDocument {
        accounts,
        settings: pige_core::settings::Settings {
            notifications,
            ..pige_core::settings::Settings::default()
        },
        ..pige_core::config::ConfigDocument::default()
    };
    serde_json::to_vec_pretty(&doc).unwrap()
}

#[tokio::test]
async fn restore_replaces_accounts_and_settings() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let added = api::add_account(input("Keep", "keep@example.com"))
        .await
        .unwrap();
    let keep = api::account(&added.accounts[0].id).unwrap();
    api::add_account(input("Drop", "drop@example.com"))
        .await
        .unwrap();

    let bytes = backup_document(vec![keep], false);
    harness
        .backups
        .write("pige-backup-2026-10-21-140530.json", &bytes)
        .unwrap();

    let outcome = api::restore_config("pige-backup-2026-10-21-140530.json".to_string())
        .await
        .expect("restore");
    assert!(!outcome.settings.notifications);

    let labels: Vec<String> = api::snapshot()
        .accounts
        .into_iter()
        .map(|account| account.label)
        .collect();
    assert_eq!(labels, vec!["Keep".to_string()]);
}

#[tokio::test]
async fn restore_keeps_surviving_cache_and_drops_the_rest() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let added = api::add_account(input("Keep", "keep@example.com"))
        .await
        .unwrap();
    let keep_id = added.accounts[0].id.clone();
    let keep = api::account(&keep_id).unwrap();
    let dropped = api::add_account(input("Drop", "drop@example.com"))
        .await
        .unwrap();
    let drop_id = dropped
        .accounts
        .iter()
        .find(|account| account.label == "Drop")
        .unwrap()
        .id
        .clone();

    let keep_folder = folder("inbox-keep", &keep_id, "INBOX", FolderKind::Inbox, 1);
    let drop_folder = folder("inbox-drop", &drop_id, "INBOX", FolderKind::Inbox, 1);
    {
        let store = harness.open_store();
        store.upsert_folder(&keep_folder).unwrap();
        store
            .upsert_message(&stored_message(&keep_folder, 1))
            .unwrap();
        store.upsert_folder(&drop_folder).unwrap();
        store
            .upsert_message(&stored_message(&drop_folder, 2))
            .unwrap();
    }

    let bytes = backup_document(vec![keep], true);
    harness
        .backups
        .write("pige-backup-2026-10-21-140530.json", &bytes)
        .unwrap();
    api::restore_config("pige-backup-2026-10-21-140530.json".to_string())
        .await
        .expect("restore");

    let store = harness.open_store();
    assert_eq!(store.messages(&keep_folder.id, 10, None).unwrap().len(), 1);
    assert!(
        store
            .messages(&drop_folder.id, 10, None)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn restore_deletes_credentials_of_dropped_accounts() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let kept = api::add_account(input("Keep", "keep@example.com"))
        .await
        .unwrap();
    let keep_id = kept.accounts[0].id.clone();
    let keep = api::account(&keep_id).unwrap();
    let dropped = api::add_account(input("Drop", "drop@example.com"))
        .await
        .unwrap();
    let drop_id = dropped
        .accounts
        .iter()
        .find(|account| account.label == "Drop")
        .unwrap()
        .id
        .clone();
    assert!(harness.credentials.get(&drop_id).unwrap().is_some());

    let bytes = backup_document(vec![keep], true);
    harness
        .backups
        .write("pige-backup-2026-10-21-140530.json", &bytes)
        .unwrap();
    api::restore_config("pige-backup-2026-10-21-140530.json".to_string())
        .await
        .expect("restore");

    assert_eq!(
        harness.credentials.get(&drop_id).unwrap(),
        None,
        "a dropped account's password must not linger"
    );
    assert!(harness.credentials.get(&keep_id).unwrap().is_some());
}

#[tokio::test]
async fn restore_writes_a_pre_restore_copy() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let added = api::add_account(input("Keep", "keep@example.com"))
        .await
        .unwrap();
    let keep = api::account(&added.accounts[0].id).unwrap();

    let bytes = backup_document(vec![keep], true);
    harness
        .backups
        .write("pige-backup-2026-10-21-140530.json", &bytes)
        .unwrap();
    api::restore_config("pige-backup-2026-10-21-140530.json".to_string())
        .await
        .expect("restore");

    let document = harness.dir.path().join("config").join("pige.json");
    let pre = std::path::PathBuf::from(format!("{}.pre-restore", document.display()));
    assert!(pre.exists(), "a pre-restore copy must be kept");
}

#[tokio::test]
async fn restore_rejects_a_bad_name_and_leaves_state() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    api::add_account(input("Personal", "ada@example.com"))
        .await
        .unwrap();

    assert!(
        api::restore_config("../../etc/passwd".to_string())
            .await
            .is_err()
    );
    assert_eq!(api::snapshot().accounts.len(), 1);
    let _ = &harness;
}

#[tokio::test]
async fn a_corrupt_document_surfaces_a_startup_warning_once() {
    let _guard = TEST_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    seed_sqlite_account(&dir, "recovered", "Recovered");
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let path = pige_core::config::document_path(&config_dir);
    std::fs::write(&path, b"{ not json").unwrap();

    api::reset_for_tests();
    api::init(test_config(&dir)).unwrap();

    let warning = api::take_startup_warning().expect("a warning must reach the shell");
    assert!(warning.contains("set aside"), "{warning}");
    assert!(api::take_startup_warning().is_none(), "shown once");
}

#[tokio::test]
async fn an_unreadable_configuration_blocks_writes_and_is_preserved() {
    let _guard = TEST_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    seed_sqlite_account(&dir, "acct", "Original");
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    // A directory where the document should be: reading it fails, and it must
    // never be replaced by a later write.
    let path = pige_core::config::document_path(&config_dir);
    std::fs::create_dir(&path).unwrap();

    api::reset_for_tests();
    api::init(test_config(&dir)).unwrap();
    assert!(
        api::snapshot()
            .accounts
            .iter()
            .any(|a| a.label == "Original")
    );

    let result = api::rename_account(&AccountId("acct".to_string()), "Changed").await;
    assert!(
        result.is_err(),
        "a write over an unreadable file must be refused"
    );
    assert!(
        path.is_dir(),
        "the unreadable configuration must be preserved"
    );
    assert!(
        api::snapshot()
            .accounts
            .iter()
            .any(|a| a.label == "Original")
    );
}

#[tokio::test]
async fn restore_reports_credentials_it_could_not_delete() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let kept = api::add_account(input("Keep", "keep@example.com"))
        .await
        .unwrap();
    let keep = api::account(&kept.accounts[0].id).unwrap();
    api::add_account(input("Drop", "drop@example.com"))
        .await
        .unwrap();

    let bytes = backup_document(vec![keep], true);
    harness
        .backups
        .write("pige-backup-2026-10-21-140530.json", &bytes)
        .unwrap();
    harness.credentials.fail_delete();

    let outcome = api::restore_config("pige-backup-2026-10-21-140530.json".to_string())
        .await
        .expect("restore");
    assert!(
        !outcome.warnings.is_empty(),
        "a password that could not be cleared must be reported"
    );
}

#[tokio::test]
async fn factory_reset_clears_accounts_settings_cache_and_credentials() {
    let _guard = TEST_LOCK.lock().await;
    let harness = Harness::new();
    let added = api::add_account(input("Personal", "ada@example.com"))
        .await
        .unwrap();
    let id = added.accounts[0].id.clone();

    let inbox = folder("inbox-1", &id, "INBOX", FolderKind::Inbox, 1);
    {
        let store = harness.open_store();
        store.upsert_folder(&inbox).unwrap();
        store.upsert_message(&stored_message(&inbox, 1)).unwrap();
    }
    let mut settings = api::settings();
    settings.notifications = false;
    api::save_settings(&settings).unwrap();

    let outcome = api::factory_reset().await.expect("factory reset");
    assert!(outcome.snapshot.accounts.is_empty());
    assert_eq!(outcome.settings, pige_core::settings::Settings::default());
    assert_eq!(harness.credentials.get(&id).unwrap(), None);

    let store = harness.open_store();
    assert!(store.accounts().unwrap().is_empty());
    assert!(store.messages(&inbox.id, 10, None).unwrap().is_empty());
}

#[tokio::test]
async fn migrating_settings_clears_the_old_meta_row() {
    let _guard = TEST_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    seed_sqlite_account(&dir, "acct", "Personal");
    {
        let store = Store::open(dir.path().join("data").join(DB_FILE_NAME)).unwrap();
        store
            .set_meta("settings", r#"{"notifications":false}"#)
            .unwrap();
    }

    api::reset_for_tests();
    api::init(test_config(&dir)).unwrap();

    let store = Store::open(dir.path().join("data").join(DB_FILE_NAME)).unwrap();
    assert_eq!(store.get_meta("settings").unwrap(), None);
    assert!(!api::settings().notifications);
}

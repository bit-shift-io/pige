//! Snapshot build cost.
//!
//! `api::snapshot()` runs on every model-changing core event, so its cost is
//! what the UI pays per event. This measures it against a synthetic mailbox:
//! three accounts with many folders, a few thousand cached messages, and an
//! outbox holding large queued messages next to real drafts.
//!
//! The `#[ignore]`d test is a measurement, not a gate: run it with
//! `cargo test -p pige_core --test snapshot_perf --release -- --ignored --nocapture`.
//! The deterministic test pins the property the measurement relies on: the
//! drafts shown in a snapshot never carry message blobs.
//!
//! Every fixture address is `example.com`; no real mail is touched.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pige_core::account::{Account, AccountId, MailBackend, Security, ServerConfig};
use pige_core::api::{self, Config, DB_FILE_NAME};
use pige_core::mail::{
    Address, AttachmentDisposition, Flags, Folder, FolderId, FolderKind, MessageHeader, MessageId,
    ThreadId,
};
use pige_core::platform::fake::{
    FakeBackupStore, FakeCredentials, FakeNotifier, FakeOpener, FakeTransportFactory,
};
use pige_core::providers::SubmissionAttachment;
use pige_core::providers::fake::FakeProviderFactory;
use pige_core::send::{OutgoingMessage, queue_submission, save_draft_with_parts};
use pige_core::{Store, StoredMessage};
use tempfile::TempDir;

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn account(id: &str) -> Account {
    Account {
        id: AccountId(id.to_string()),
        label: id.to_string(),
        email: format!("{id}@example.com"),
        display_name: id.to_string(),
        backend: MailBackend::ImapSmtp {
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

fn outgoing(account: &AccountId, subject: &str) -> OutgoingMessage {
    OutgoingMessage {
        account_id: account.clone(),
        to: vec![Address::new(None, "to@example.com")],
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: subject.to_string(),
        body: "A short body.\n".repeat(20),
        in_reply_to: None,
        references: Vec::new(),
    }
}

fn attachment(index: usize, bytes: usize) -> SubmissionAttachment {
    SubmissionAttachment {
        id: format!("att-{index}"),
        filename: format!("file-{index}.bin"),
        content_type: "application/octet-stream".to_string(),
        bytes: vec![0x5a; bytes],
        content_id: None,
        disposition: AttachmentDisposition::Attachment,
    }
}

struct Fixture {
    _dir: TempDir,
    _path: PathBuf,
}

fn install(messages: usize, drafts: usize, queued: usize, attachment_bytes: usize) -> Fixture {
    let dir = TempDir::new().expect("temp dir");
    let data = dir.path().join("data");
    let path = data.join(DB_FILE_NAME);
    {
        let store = Store::open(&path).unwrap();
        store.migrate().unwrap();
        let accounts = ["one", "two", "three"].map(account);
        for account in &accounts {
            store.upsert_account(account).unwrap();
            for index in 0..25 {
                store
                    .upsert_folder(&Folder {
                        id: FolderId(format!("{}-f{index}", account.id.0)),
                        account_id: account.id.clone(),
                        name: if index == 0 {
                            "INBOX".to_string()
                        } else {
                            format!("Folder {index}")
                        },
                        delimiter: Some("/".to_string()),
                        kind: if index == 0 {
                            FolderKind::Inbox
                        } else {
                            FolderKind::Other
                        },
                        unread: 3,
                        total: 100,
                        uidvalidity: Some(1),
                        uidnext: Some(2),
                    })
                    .unwrap();
            }
        }
        let first = &accounts[0];
        for index in 0..messages {
            store
                .upsert_message(&StoredMessage {
                    id: MessageId(format!("m-{index}")),
                    account_id: first.id.clone(),
                    folder_id: Some(FolderId(format!("{}-f0", first.id.0))),
                    uid: None,
                    uidvalidity: None,
                    header: MessageHeader {
                        message_id: Some(format!("<m{index}@example.com>")),
                        in_reply_to: None,
                        references: Vec::new(),
                        subject: format!("Subject number {index}"),
                        from: vec![Address::new(None, "sender@example.com")],
                        to: Vec::new(),
                        cc: Vec::new(),
                        reply_to: Vec::new(),
                        bcc: Vec::new(),
                        date: 1_700_000_000 + index as i64,
                        size: 2048,
                    },
                    flags: Flags::default(),
                    thread_id: ThreadId(format!("t-{index}")),
                    snippet: "A snippet of the message body for the list row.".to_string(),
                    has_attachments: false,
                })
                .unwrap();
        }
        for index in 0..drafts {
            save_draft_with_parts(
                &store,
                outgoing(&first.id, &format!("Draft {index}")),
                &[attachment(index, attachment_bytes)],
            )
            .unwrap();
        }
        for index in 0..queued {
            queue_submission(
                &store,
                outgoing(&first.id, &format!("Queued {index}")),
                vec![attachment(index, attachment_bytes)],
            )
            .unwrap();
        }
    }

    api::reset_for_tests();
    api::init(Config {
        data_dir: data,
        cache_dir: dir.path().join("cache"),
        config_dir: dir.path().join("config"),
        credentials: Arc::new(FakeCredentials::default()),
        notifier: Arc::new(FakeNotifier::default()),
        opener: Arc::new(FakeOpener::default()),
        providers: Arc::new(FakeProviderFactory::new()),
        transport: Arc::new(FakeTransportFactory::default()),
        backups: Arc::new(FakeBackupStore::new()),
        auth: None,
    })
    .expect("init api");
    Fixture {
        _dir: dir,
        _path: path,
    }
}

fn time<T>(iterations: u32, mut work: impl FnMut() -> T) -> (Duration, Duration) {
    let mut samples: Vec<Duration> = (0..iterations)
        .map(|_| {
            let start = Instant::now();
            std::hint::black_box(work());
            start.elapsed()
        })
        .collect();
    samples.sort();
    let mean = samples.iter().sum::<Duration>() / iterations;
    (
        mean,
        samples[(samples.len() * 95 / 100).min(samples.len() - 1)],
    )
}

#[test]
fn snapshot_drafts_carry_no_message_blobs() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let _fixture = install(10, 3, 2, 64 * 1024);

    let snapshot = api::snapshot();
    assert_eq!(snapshot.drafts.len(), 3, "queued mail is not a draft");
    for draft in &snapshot.drafts {
        assert!(draft.raw.is_none(), "list drafts must not load raw bytes");
        assert!(
            draft.prepared.as_ref().is_none_or(|p| p.raw.is_none()),
            "list drafts must not load prepared bytes"
        );
    }
}

#[test]
#[ignore = "measurement: run with --release --ignored --nocapture"]
fn measure_snapshot_build() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    // 3,000 cached messages; 20 drafts and 20 queued sends carrying 2 MiB each.
    let fixture = install(3_000, 20, 20, 2 * 1024 * 1024);
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(api::select_unified())
        .expect("select unified");

    let (mean, p95) = time(200, api::snapshot);
    println!("snapshot (drafts with parts):   mean {mean:?}  p95 {p95:?}");

    // Once a message has been prepared for sending (and after it is sent),
    // its row keeps whole RFC822 blobs. Model 40 such rows at 2 MiB each.
    {
        let conn = rusqlite::Connection::open(&fixture._path).unwrap();
        conn.execute(
            "UPDATE outbox SET raw = zeroblob(2097152), prepared_raw = zeroblob(2097152)",
            [],
        )
        .unwrap();
    }

    let (mean, p95) = time(200, api::snapshot);
    println!("snapshot (rows hold blobs):     mean {mean:?}  p95 {p95:?}");

    // What the snapshot used to pay for drafts alone: every outbox row with
    // its blobs, filtered to drafts in Rust.
    let store = Store::open(&fixture._path).unwrap();
    let (mean, p95) = time(50, || store.outbox_drafts(None).unwrap());
    println!("old drafts query (full rows):   mean {mean:?}  p95 {p95:?}");
    let (mean, p95) = time(200, || store.outbox_draft_rows().unwrap());
    println!("new drafts query (list rows):   mean {mean:?}  p95 {p95:?}");
    let (mean, p95) = time(200, || store.view(None, true, 50).unwrap());
    println!("store.view (sections + list):   mean {mean:?}  p95 {p95:?}");
}

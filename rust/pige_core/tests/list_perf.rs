//! Conversation-list latency on a large synthetic folder.
//!
//! `#[ignore]`d so the normal run stays fast. Record numbers with:
//!
//! ```text
//! cd rust && cargo test -p pige_core --test list_perf -- --ignored --nocapture
//! ```

use std::time::{Duration, Instant};

use pige_core::{
    Account, AccountId, Address, AuthKind, Flags, Folder, FolderId, FolderKind, MessageHeader,
    MessageId, Security, ServerConfig, Store, StoredMessage, ThreadId, Uid,
};
use tempfile::TempDir;

const MESSAGES: u32 = 20_000;
const PER_THREAD: u32 = 4;
const RUNS: usize = 20;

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

fn seed(store: &Store, id: &str, messages: u32) -> FolderId {
    let account = account(id);
    store.upsert_account(&account).unwrap();
    let inbox = Folder {
        id: FolderId(format!("{id}-inbox")),
        account_id: account.id.clone(),
        name: "INBOX".to_string(),
        delimiter: Some("/".to_string()),
        kind: FolderKind::Inbox,
        unread: 0,
        total: messages,
        uidvalidity: Some(1),
        uidnext: Some(messages + 1),
    };
    store.upsert_folder(&inbox).unwrap();
    for index in 0..messages {
        let thread = index % (messages / PER_THREAD);
        let message = StoredMessage {
            id: MessageId(format!("{id}-message-{index}")),
            account_id: account.id.clone(),
            folder_id: Some(inbox.id.clone()),
            uid: Some(Uid(index + 1)),
            uidvalidity: Some(1),
            header: MessageHeader {
                message_id: Some(format!("<{id}-{index}@example.com>")),
                in_reply_to: None,
                references: Vec::new(),
                subject: format!("Conversation {thread} with a reasonably long subject line"),
                from: vec![Address::new(
                    Some(format!("Sender {index}")),
                    "sender@example.com",
                )],
                to: vec![Address::new(None, "inbox@example.com")],
                cc: Vec::new(),
                reply_to: Vec::new(),
                bcc: Vec::new(),
                date: 1_700_000_000 + i64::from(index) * 60,
                size: 4096,
            },
            flags: if index % 3 == 0 {
                Flags::default()
            } else {
                Flags {
                    seen: true,
                    ..Flags::default()
                }
            },
            thread_id: ThreadId(format!("{id}-thread-{thread}")),
            snippet: if index % 7 == 0 {
                String::new()
            } else {
                format!("Preview text for message {index} which is fairly ordinary")
            },
            has_attachments: index % 11 == 0,
        };
        store.upsert_message(&message).unwrap();
    }
    inbox.id
}

fn measure(label: &str, mut run: impl FnMut()) {
    for _ in 0..3 {
        run();
    }
    let mut samples = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let started = Instant::now();
        run();
        samples.push(started.elapsed());
    }
    samples.sort_unstable();
    let median = samples[RUNS / 2];
    let mean: Duration = samples.iter().sum::<Duration>() / RUNS as u32;
    println!(
        "{label}: median={median:?} mean={mean:?} max={:?}",
        samples[RUNS - 1]
    );
}

#[test]
#[ignore = "performance measurement; run explicitly with --ignored --nocapture"]
fn conversation_list_latency_on_20k_messages() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path().join("pige.db")).unwrap();
    store.migrate().unwrap();
    let seeding = Instant::now();
    let inbox = seed(&store, "big", MESSAGES);
    let _ = seed(&store, "small", 2_000);
    println!(
        "seeded {} messages in {:?}",
        MESSAGES + 2_000,
        seeding.elapsed()
    );

    let first = store.conversations(&inbox, 51, None).unwrap();
    assert_eq!(first.len(), 51);
    assert_eq!(first[0].message_count, PER_THREAD);

    measure("folder conversations (limit 51)", || {
        let rows = store.conversations(&inbox, 51, None).unwrap();
        assert_eq!(rows.len(), 51);
    });
    let cursor = first[50].date;
    measure("folder conversations page 2 (before_date)", || {
        let rows = store.conversations(&inbox, 51, Some(cursor)).unwrap();
        assert_eq!(rows.len(), 51);
    });
    measure("unified conversations (limit 51)", || {
        let rows = store.unified_conversations(51).unwrap();
        assert_eq!(rows.len(), 51);
    });
    measure("snapshot view (folder)", || {
        store.view(Some(&inbox), false, 50).unwrap();
    });
}

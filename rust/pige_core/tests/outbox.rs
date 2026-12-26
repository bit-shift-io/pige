//! Offline outbox tests: durable queueing, draft round-trips, and the
//! no-duplicate guarantee when SMTP succeeds but the Sent APPEND fails.

use async_trait::async_trait;
use base64::Engine;
use pige_core::mail::{Uid, parse_header_block};
use pige_core::{
    Account, AccountId, Address, AuthKind, Flags, Folder, FolderId, FolderKind, Security,
    ServerConfig, Store,
    api::{self, AccountInput, Config, DB_FILE_NAME},
    platform::fake::{FakeCredentials, FakeNotifier, FakeOpener, FakeTransportFactory},
    providers::{OperationContext, imap::ImapDrafts},
    send::{
        DraftSync, DraftSyncState, OutboxId, OutboxState, OutgoingMessage, flush_draft_pushes,
        outbox::{
            discard_draft, drafts, flush_outbox, flush_outbox_smtp_only, list_outbox, outbox_entry,
            queue_send, save_draft, update_draft,
        },
        pull_drafts, push_draft, raw_message_id,
    },
    transport::{FakeTransport, RemoteFolder, RemoteMessage, SendError, SmtpSender},
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::{Mutex, Semaphore};

/// Small builder so the scripted folder map stays a one-liner per test.
trait MessagesBuilder {
    fn push_message(&mut self, message: RemoteMessage);
}

impl MessagesBuilder for HashMap<String, Vec<RemoteMessage>> {
    fn push_message(&mut self, message: RemoteMessage) {
        self.entry("Drafts".to_string()).or_default().push(message);
    }
}

fn account() -> Account {
    Account {
        id: AccountId("account-1".to_string()),
        label: "Personal".to_string(),
        email: "ada@example.com".to_string(),
        display_name: "Ada Lovelace".to_string(),
        backend: pige_core::account::MailBackend::ImapSmtp {
            username: "ada@example.com".to_string(),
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

fn open_store(dir: &TempDir) -> Store {
    let store = Store::open(dir.path().join("pige.db")).expect("open store");
    store.migrate().expect("migrate store");
    store
}

fn seed_account(store: &Store) {
    store.upsert_account(&account()).unwrap();
    store
        .upsert_folder(&Folder {
            id: FolderId("sent-folder".to_string()),
            account_id: account().id,
            name: "Sent".to_string(),
            delimiter: Some("/".to_string()),
            kind: FolderKind::Sent,
            unread: 0,
            total: 0,
            uidvalidity: Some(1),
            uidnext: Some(1),
        })
        .unwrap();
}

/// The scripted IMAP folder set the API harness registers: an inbox, the Sent
/// role folder for Sent-copy APPENDs, and the Drafts role folder.
fn draft_folders() -> Vec<RemoteFolder> {
    vec![
        RemoteFolder {
            name: "INBOX".to_string(),
            delimiter: Some("/".to_string()),
            kind: FolderKind::Inbox,
            selectable: true,
        },
        RemoteFolder {
            name: "Sent".to_string(),
            delimiter: Some("/".to_string()),
            kind: FolderKind::Sent,
            selectable: true,
        },
        RemoteFolder {
            name: "Drafts".to_string(),
            delimiter: Some("/".to_string()),
            kind: FolderKind::Drafts,
            selectable: true,
        },
    ]
}

fn message(subject: &str) -> OutgoingMessage {
    OutgoingMessage {
        account_id: account().id,
        to: vec![Address::new(
            Some("Charles Babbage".to_string()),
            "charles@example.com",
        )],
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: subject.to_string(),
        body: "Hello from the outbox.".to_string(),
        in_reply_to: None,
        references: Vec::new(),
    }
}

#[derive(Default)]
struct RecordingSmtp {
    calls: Vec<Vec<u8>>,
}

#[async_trait]
impl SmtpSender for RecordingSmtp {
    async fn send_raw(
        &mut self,
        _from: &Address,
        _recipients: &[Address],
        raw: &[u8],
    ) -> Result<(), SendError> {
        self.calls.push(raw.to_vec());
        Ok(())
    }
}

#[tokio::test]
async fn smtp_success_and_append_failure_does_not_resend() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    let account = account();
    seed_account(&store);

    let id = queue_send(&store, message("Report")).await.unwrap();
    let mut smtp = RecordingSmtp::default();
    let mut imap = FakeTransport {
        fail_append: ["Sent".to_string()].into_iter().collect(),
        ..FakeTransport::default()
    };

    let first = flush_outbox(&store, &account, &mut smtp, &mut imap)
        .await
        .expect("flush");
    assert_eq!(first.sent_local, 1);
    assert_eq!(smtp.calls.len(), 1);
    assert_eq!(imap.append_calls.len(), 1);
    assert_eq!(
        outbox_entry(&store, &id).unwrap().unwrap().state,
        OutboxState::SentLocal
    );

    let second = flush_outbox(&store, &account, &mut smtp, &mut imap)
        .await
        .expect("second flush");
    assert_eq!(second.sent_local, 1);
    // The retry is APPEND-only: SMTP must not be called a second time.
    assert_eq!(smtp.calls.len(), 1);
    assert_eq!(imap.append_calls.len(), 2);
    assert_eq!(
        outbox_entry(&store, &id).unwrap().unwrap().state,
        OutboxState::SentLocal
    );

    imap.fail_append.clear();
    let third = flush_outbox(&store, &account, &mut smtp, &mut imap)
        .await
        .expect("third flush");
    assert_eq!(third.sent, 1);
    assert_eq!(smtp.calls.len(), 1);
    assert_eq!(
        outbox_entry(&store, &id).unwrap().unwrap().state,
        OutboxState::Sent
    );
}

#[tokio::test]
async fn a_mime_error_fails_the_row_instead_of_retrying_forever() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    let account = account();
    seed_account(&store);

    // This passes the compose UI's lenient `local@domain` check but is rejected
    // by lettre/email_address because the local part has consecutive dots.
    let mut message = message("Bad recipient");
    message.to = vec![Address::new(None, "ada..b@example.com")];
    let id = queue_send(&store, message).await.unwrap();

    let mut smtp = RecordingSmtp::default();
    let mut imap = FakeTransport::default();
    let report = flush_outbox(&store, &account, &mut smtp, &mut imap)
        .await
        .unwrap();

    assert_eq!(report.failed, 1);
    assert_eq!(report.queued, 0);
    assert!(smtp.calls.is_empty());
    assert!(imap.append_calls.is_empty());
    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(entry.state, OutboxState::Failed);
    assert!(entry.error.unwrap().contains("invalid address"));

    // A second flush must not retry the terminal row.
    let report = flush_outbox(&store, &account, &mut smtp, &mut imap)
        .await
        .unwrap();
    assert_eq!(report.failed, 0);
    assert!(smtp.calls.is_empty());
}

#[tokio::test]
async fn an_empty_recipient_message_fails_permanently() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    let account = account();
    seed_account(&store);

    let mut message = message("No recipients");
    message.to.clear();
    message.cc.clear();
    message.bcc.clear();
    let id = queue_send(&store, message).await.unwrap();

    let mut smtp = RecordingSmtp::default();
    let mut imap = FakeTransport::default();
    let report = flush_outbox(&store, &account, &mut smtp, &mut imap)
        .await
        .unwrap();

    assert_eq!(report.failed, 1);
    assert_eq!(report.queued, 0);
    assert!(smtp.calls.is_empty());
    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(entry.state, OutboxState::Failed);
    assert!(entry.error.unwrap().contains("no recipients"));
}

#[tokio::test]
async fn smtp_alone_delivers_and_leaves_only_the_append_pending() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    let account = account();
    seed_account(&store);

    let id = queue_send(&store, message("SMTP only")).await.unwrap();
    let mut smtp = RecordingSmtp::default();
    let report = flush_outbox_smtp_only(&store, &account, &mut smtp)
        .await
        .unwrap();

    assert_eq!(report.sent_local, 1);
    assert_eq!(report.errors.len(), 1);
    assert!(report.errors[0].contains("IMAP is unavailable"));
    assert_eq!(smtp.calls.len(), 1);
    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(entry.state, OutboxState::SentLocal);
    assert!(entry.error.unwrap().contains("IMAP is unavailable"));

    // When IMAP returns, the retry appends only; SMTP is not called again.
    let mut imap = FakeTransport::default();
    let report = flush_outbox(&store, &account, &mut smtp, &mut imap)
        .await
        .unwrap();
    assert_eq!(report.sent, 1);
    assert_eq!(smtp.calls.len(), 1);
    assert_eq!(imap.append_calls.len(), 1);
    assert_eq!(
        outbox_entry(&store, &id).unwrap().unwrap().state,
        OutboxState::Sent
    );
}

#[tokio::test]
async fn queued_mail_is_persisted_before_any_network_work() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    seed_account(&store);

    let id = queue_send(&store, message("Queued")).await.unwrap();

    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(entry.state, OutboxState::Queued);
    assert_eq!(entry.message.subject, "Queued");
    assert_eq!(list_outbox(&store, None).unwrap().len(), 1);

    let mut smtp = RecordingSmtp::default();
    let mut imap = FakeTransport::default();
    let report = flush_outbox(&store, &account(), &mut smtp, &mut imap)
        .await
        .unwrap();

    assert_eq!(report.sent, 1);
    assert_eq!(smtp.calls.len(), 1);
    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(entry.state, OutboxState::Sent);
    // The bytes persisted on the row are exactly the bytes that were sent.
    assert_eq!(entry.raw.as_deref(), Some(smtp.calls[0].as_slice()));
}

#[tokio::test]
async fn an_interrupted_sending_row_is_never_resent() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    let account = account();
    seed_account(&store);

    let id = queue_send(&store, message("Interrupted")).await.unwrap();
    // Simulate a crash after the message was claimed for sending but before the
    // SMTP acceptance was recorded.
    store
        .set_outbox_state(&id, OutboxState::Sending, None)
        .unwrap();

    let mut smtp = RecordingSmtp::default();
    let mut imap = FakeTransport::default();
    let report = flush_outbox(&store, &account, &mut smtp, &mut imap)
        .await
        .unwrap();

    assert_eq!(report.uncertain, 1);
    assert_eq!(report.failed, 0);
    assert!(smtp.calls.is_empty());
    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(entry.state, OutboxState::Uncertain);
    assert!(entry.error.unwrap().contains("unknown"));
}

#[test]
fn draft_provider_identity_round_trips_through_the_schema_migration() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("pige.db");
    {
        let store = Store::open(&path).unwrap();
        // Build the *actual* pre-draft-sync schema (v16), then insert a draft
        // row through that schema itself, exactly as an older binary wrote it.
        store.migrate_to(16).unwrap();
        store.upsert_account(&account()).unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO outbox (id, account_id, subject, body, state)
             VALUES ('legacy-draft', 'account-1', 'Legacy', 'older body', 'draft')",
            [],
        )
        .unwrap();
    }

    let store = Store::open(&path).unwrap();
    store.migrate().unwrap();
    assert_eq!(store.schema_version().unwrap(), pige_core::SCHEMA_VERSION);

    // The legacy draft reads back with no provider identity at all.
    let legacy = outbox_entry(&store, &OutboxId("legacy-draft".to_string()))
        .unwrap()
        .unwrap();
    assert_eq!(legacy.draft, DraftSync::default());
    assert_eq!(legacy.message.subject, "Legacy");

    // A fresh draft starts out owing the provider a push.
    let id = save_draft(&store, message("Fresh")).unwrap();
    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(entry.draft.state, Some(DraftSyncState::PendingPush));
    assert_eq!(entry.draft.remote_id, None);
    assert_eq!(entry.draft.remote_folder, None);
}

#[test]
fn drafts_round_trip_and_are_not_sent() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    seed_account(&store);

    let id = save_draft(&store, message("Draft subject")).unwrap();
    let saved = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(saved.state, OutboxState::Draft);
    assert_eq!(saved.message.subject, "Draft subject");
    assert_eq!(drafts(&store, None).unwrap().len(), 1);

    let mut edited = message("Edited draft");
    edited.body = "Edited body.".to_string();
    update_draft(&store, &id, &edited).unwrap();
    let saved = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(saved.message.subject, "Edited draft");
    assert_eq!(saved.message.body, "Edited body.");

    assert!(discard_draft(&store, &id).unwrap());
    assert!(outbox_entry(&store, &id).unwrap().is_none());
    assert!(drafts(&store, None).unwrap().is_empty());
}

#[tokio::test]
async fn draft_list_rows_match_the_drafts_but_carry_no_message_blobs() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    seed_account(&store);

    let draft = save_draft(&store, message("A draft")).unwrap();
    // A queued message is not a draft and must not appear in the list rows.
    queue_send(&store, message("Queued")).await.unwrap();

    let rows = store.outbox_draft_rows().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, draft);
    assert_eq!(rows[0].message.subject, "A draft");
    assert!(rows[0].raw.is_none());
    assert!(rows[0].prepared.as_ref().is_none_or(|p| p.raw.is_none()));
}

#[test]
fn a_failed_append_keeps_the_raw_message_for_a_retry() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    seed_account(&store);
    let id = save_draft(&store, message("Draft")).unwrap();
    store.set_outbox_raw(&id, b"raw message bytes").unwrap();
    let entry: OutboxId = id.clone();
    assert_eq!(
        outbox_entry(&store, &entry)
            .unwrap()
            .unwrap()
            .raw
            .as_deref(),
        Some(b"raw message bytes".as_slice())
    );
}

#[test]
fn outbox_states_round_trip_through_their_storage_names() {
    for state in [
        OutboxState::Draft,
        OutboxState::Queued,
        OutboxState::Sending,
        OutboxState::SentLocal,
        OutboxState::Sent,
        OutboxState::Failed,
    ] {
        assert_eq!(OutboxState::from_db(state.as_str()), Some(state));
    }
    assert_eq!(OutboxState::from_db("bogus"), None);
    assert!(!Flags::default().seen);
}

static API_LOCK: Mutex<()> = Mutex::const_new(());

struct ApiHarness {
    dir: TempDir,
    factory: Arc<FakeTransportFactory>,
}

impl ApiHarness {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let credentials = Arc::new(FakeCredentials::default());
        let factory = Arc::new(FakeTransportFactory::default());
        api::reset_for_tests();
        api::init(Config {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
            config_dir: dir.path().join("config"),
            providers: Arc::new(pige_core::providers::imap::imap_registry(
                factory.clone(),
                credentials.clone(),
            )),
            credentials,
            notifier: Arc::new(FakeNotifier::default()),
            opener: Arc::new(FakeOpener::default()),
            transport: factory.clone(),
            backups: Arc::new(pige_core::platform::fake::FakeBackupStore::new()),
            auth: None,
        })
        .unwrap();
        Self { dir, factory }
    }

    fn store(&self) -> Store {
        let store = Store::open(self.dir.path().join("data").join(DB_FILE_NAME)).unwrap();
        store.migrate().unwrap();
        store
    }

    async fn add_account(&self) -> AccountId {
        let snapshot = api::add_account(AccountInput {
            label: "Personal".to_string(),
            email: "ada@example.com".to_string(),
            display_name: "Ada Lovelace".to_string(),
            username: "ada@example.com".to_string(),
            password: "secret".to_string(),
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
        })
        .await
        .unwrap();
        snapshot.accounts[0].id.clone()
    }

    fn add_transport(&self, id: &AccountId) {
        self.factory.add_transport(
            id.clone(),
            FakeTransport {
                folders: draft_folders(),
                ..FakeTransport::default()
            },
        );
    }

    /// The save/update kick pushes in the background; poll briefly for the
    /// provider call to land so tests stay deterministic without sleeping a
    /// fixed amount.
    async fn wait_for_draft_appends(&self, id: &AccountId, count: usize) -> FakeTransport {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(transport) = self.factory.transport(id).await
                && transport.append_calls.len() >= count
            {
                return transport;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the draft was not appended to the Drafts folder in time"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn wait_for_draft_append(&self, id: &AccountId) -> FakeTransport {
        self.wait_for_draft_appends(id, 1).await
    }

    /// Poll until the fake server has recorded at least one deletion.
    async fn wait_for_draft_delete(&self, id: &AccountId) -> FakeTransport {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(transport) = self.factory.transport(id).await
                && !transport.delete_calls.is_empty()
            {
                return transport;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the server draft copy was not deleted in time"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn api_message(account: AccountId) -> OutgoingMessage {
    OutgoingMessage {
        account_id: account,
        to: vec![Address::new(None, "charles@example.com")],
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: "Offline".to_string(),
        body: "Queued body".to_string(),
        in_reply_to: None,
        references: Vec::new(),
    }
}

#[tokio::test]
async fn api_queues_when_smtp_is_offline_and_sync_retries() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    harness.add_transport(&id);
    harness.factory.fail_smtp(id.clone());

    let outcome = api::send_mail(api_message(id.clone()), Vec::new())
        .await
        .unwrap();
    assert!(outcome.queued);
    assert!(harness.factory.sent_raw().is_empty());
    let queued = harness.store().outbox_items(Some(&id)).unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].state, OutboxState::Queued);

    harness.factory.succeed_smtp(&id);
    api::sync_all().await.unwrap();
    assert_eq!(harness.factory.sent_raw().len(), 1);
    let sent = harness.store().outbox_items(Some(&id)).unwrap();
    assert_eq!(sent[0].state, OutboxState::Sent);
}

#[tokio::test]
async fn api_sends_online_and_appends_to_sent_once() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    harness.add_transport(&id);
    api::sync_account(&id).await.unwrap();

    let outcome = api::send_mail(api_message(id.clone()), Vec::new())
        .await
        .unwrap();
    assert!(!outcome.queued);
    assert_eq!(harness.factory.sent_raw().len(), 1);

    let transport = harness.factory.transport(&id).await.unwrap();
    assert_eq!(transport.append_calls.len(), 1);
    assert_eq!(transport.append_calls[0].0, "Sent");
    assert!(transport.append_calls[0].2.seen);
    assert_eq!(
        harness.store().outbox_items(Some(&id)).unwrap()[0].state,
        OutboxState::Sent
    );

    // A later sync must not resend or re-append the delivered row.
    api::sync_all().await.unwrap();
    assert_eq!(harness.factory.sent_raw().len(), 1);
}

#[tokio::test]
async fn api_reports_a_permanent_mime_failure_instead_of_queueing() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    harness.add_transport(&id);

    let mut message = api_message(id.clone());
    message.to = vec![Address::new(None, "ada..b@example.com")];
    let error = api::send_mail(message, Vec::new())
        .await
        .expect_err("permanent MIME failure");
    assert!(error.contains("invalid address"), "{error}");

    let entry = harness.store().outbox_items(Some(&id)).unwrap().remove(0);
    assert_eq!(entry.state, OutboxState::Failed);
    assert!(entry.error.unwrap().contains("invalid address"));
}

#[tokio::test]
async fn sync_flush_cannot_uncertain_an_in_flight_smtp_send() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    harness.add_transport(&id);

    // Hold the SMTP send in flight after it starts. The send owns the account
    // gate while it is delivering.
    let started = Arc::new(Semaphore::new(0));
    let pause = Arc::new(Semaphore::new(0));
    harness
        .factory
        .pause_smtp_send(started.clone(), pause.clone());

    let send_id = id.clone();
    let sending =
        tokio::spawn(async move { api::send_mail(api_message(send_id), Vec::new()).await });
    let permit = started.acquire().await.unwrap();
    drop(permit);

    // A sync must wait for the gate, so it cannot reach the outbox flush (and
    // reconcile the in-flight `submitting` row) while SMTP is mid-send.
    let syncing = tokio::spawn(async { api::sync_all().await });
    let finished_while_send_in_flight = tokio::time::timeout(Duration::from_millis(250), async {
        while !syncing.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    assert!(
        !finished_while_send_in_flight,
        "a sync flush must not run while send_mail holds the account gate"
    );

    pause.add_permits(1);
    let outcome = sending.await.unwrap().expect("the send completes");
    assert!(!outcome.queued);
    let entry = harness.store().outbox_items(Some(&id)).unwrap().remove(0);
    assert_eq!(
        entry.state,
        OutboxState::Sent,
        "the acceptance wins and the row is complete: {:?}",
        entry.error
    );
    assert_eq!(harness.factory.sent_raw().len(), 1);

    syncing.await.unwrap().unwrap();
    // The sync that followed must not resend or mark the delivered row
    // uncertain.
    assert_eq!(harness.factory.sent_raw().len(), 1);
    assert_eq!(
        harness.store().outbox_items(Some(&id)).unwrap()[0].state,
        OutboxState::Sent
    );
}

#[tokio::test]
async fn imap_unreachable_still_delivers_and_leaves_only_the_sent_copy_pending() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    harness.add_transport(&id);
    // Learn the local folder layout (including Sent) while IMAP is healthy.
    api::sync_account(&id).await.unwrap();

    harness.factory.fail_imap(id.clone());
    let outcome = api::send_mail(api_message(id.clone()), Vec::new())
        .await
        .unwrap();
    assert!(!outcome.queued);
    assert_eq!(harness.factory.sent_raw().len(), 1);
    let entry = harness.store().outbox_items(Some(&id)).unwrap().remove(0);
    assert_eq!(entry.state, OutboxState::SentLocal);
    assert!(
        entry
            .error
            .as_deref()
            .is_some_and(|error| error.contains("Sent copy")),
        "the Sent copy is the only pending work: {:?}",
        entry.error
    );

    // When IMAP returns, the retry appends only the Sent copy.
    harness.factory.succeed_imap(&id);
    api::sync_all().await.unwrap();
    assert_eq!(
        harness.factory.sent_raw().len(),
        1,
        "delivery is not repeated"
    );
    let transport = harness.factory.transport(&id).await.unwrap();
    assert_eq!(transport.append_calls.len(), 1);
    assert_eq!(
        harness.store().outbox_items(Some(&id)).unwrap()[0].state,
        OutboxState::Sent
    );
}

#[tokio::test]
async fn a_saved_draft_is_appended_to_the_drafts_folder() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    harness.add_transport(&id);

    let _draft = api::save_draft(api_message(id.clone()), Vec::new()).unwrap();

    // The save pushes promptly while online: the draft lands in the IMAP
    // Drafts folder, not anywhere else.
    let transport = harness.wait_for_draft_append(&id).await;
    assert_eq!(transport.append_calls[0].0, "Drafts");
    assert!(
        transport.append_calls[0].2.draft,
        "drafts carry the IMAP \\Draft flag"
    );

    // The row records the provider identity of the copy it pushed.
    let entry = harness.store().outbox_items(Some(&id)).unwrap().remove(0);
    assert_eq!(entry.draft.state, Some(DraftSyncState::Synced));
    assert_eq!(
        entry.draft.remote_id.as_deref(),
        raw_message_id(&transport.append_calls[0].1).as_deref(),
        "the IMAP draft identity is the draft's Message-ID"
    );
    assert_eq!(entry.draft.remote_folder.as_deref(), Some("Drafts"));
}

#[tokio::test]
async fn an_edit_replaces_the_server_draft_copy_and_keeps_the_message_id() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    // The fake server "holds" one stale draft copy in Drafts at UID 1, which
    // is what a Message-ID search will find there.
    harness.factory.add_transport(
        id.clone(),
        FakeTransport {
            folders: draft_folders(),
            search_results_by_folder: [("Drafts".to_string(), vec![Uid(1)])].into_iter().collect(),
            ..FakeTransport::default()
        },
    );

    let draft = api::save_draft(api_message(id.clone()), Vec::new()).unwrap();
    let first = harness.wait_for_draft_append(&id).await;
    let message_id = raw_message_id(&first.append_calls[0].1).expect("draft Message-ID");

    let mut edited = api_message(id.clone());
    edited.subject = "Edited".to_string();
    api::update_draft(&draft, edited, api::draft_attachments(&draft).unwrap()).unwrap();

    // The replacement appends fresh bytes and removes the copy found before
    // the append — never the new one.
    let transport = harness.wait_for_draft_appends(&id, 2).await;
    assert_eq!(transport.append_calls[1].0, "Drafts");
    assert_eq!(
        raw_message_id(&transport.append_calls[1].1).as_deref(),
        Some(message_id.as_str()),
        "the Message-ID stays stable across draft updates"
    );
    assert!(
        transport
            .delete_calls
            .iter()
            .any(|(folder, uids)| folder == "Drafts" && uids.contains(&Uid(1))),
        "the stale server copy is removed: {:?}",
        transport.delete_calls
    );

    // The row records the (unchanged) provider identity and is synced again.
    let entry = harness.store().outbox_items(Some(&id)).unwrap().remove(0);
    assert_eq!(entry.draft.state, Some(DraftSyncState::Synced));
    assert_eq!(entry.draft.remote_id.as_deref(), Some(message_id.as_str()));
}

#[tokio::test]
async fn a_discard_removes_the_server_draft_copy() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    // The fake server "holds" the pushed draft copy in Drafts at UID 7.
    harness.factory.add_transport(
        id.clone(),
        FakeTransport {
            folders: draft_folders(),
            search_results_by_folder: [("Drafts".to_string(), vec![Uid(7)])].into_iter().collect(),
            ..FakeTransport::default()
        },
    );

    let draft = api::save_draft(api_message(id.clone()), Vec::new()).unwrap();
    harness.wait_for_draft_append(&id).await;

    api::discard_draft(&draft).unwrap();
    assert!(
        api::draft(&draft).unwrap().is_none(),
        "the local row is gone immediately"
    );

    // The server copy is deleted by Message-ID search in the Drafts folder,
    // never by guessing a UID.
    let transport = harness.wait_for_draft_delete(&id).await;
    assert!(
        transport
            .delete_calls
            .iter()
            .any(|(folder, uids)| folder == "Drafts" && uids.contains(&Uid(7))),
        "the server draft copy is removed: {:?}",
        transport.delete_calls
    );
}

#[tokio::test]
async fn a_draft_discarded_offline_does_not_resurrect() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    harness.factory.add_transport(
        id.clone(),
        FakeTransport {
            folders: draft_folders(),
            ..FakeTransport::default()
        },
    );

    // A pushed draft: the fake server holds the copy in Drafts.
    let draft = api::save_draft(api_message(id.clone()), Vec::new()).unwrap();
    let pushed = harness.wait_for_draft_append(&id).await;

    // Discard while the account cannot reach the provider: the local row is
    // gone, the server copy is not.
    harness.factory.fail_imap(id.clone());
    api::discard_draft(&draft).unwrap();
    assert!(
        api::draft(&draft).unwrap().is_none(),
        "the local row is gone immediately"
    );

    // Back online, the server still holds the copy and its searches find it.
    let mut online = pushed.clone();
    online.search_results_by_folder = [(
        "Drafts".to_string(),
        pushed
            .messages
            .get("Drafts")
            .map(|messages| messages.iter().map(|message| message.uid).collect())
            .unwrap_or_default(),
    )]
    .into_iter()
    .collect();
    harness.factory.add_transport(id.clone(), online);
    harness.factory.succeed_imap(&id);

    api::sync_all().await.unwrap();

    assert!(
        api::list_drafts().unwrap().is_empty(),
        "a discarded draft must not come back from its server copy"
    );
    let transport = harness.wait_for_draft_delete(&id).await;
    assert!(
        transport
            .delete_calls
            .iter()
            .any(|(folder, _)| folder == "Drafts"),
        "the reconnecting sync drains the pending server delete: {:?}",
        transport.delete_calls
    );
}

#[tokio::test]
async fn a_pending_discard_blocks_reimport_even_when_the_delete_fails() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    harness.factory.add_transport(
        id.clone(),
        FakeTransport {
            folders: draft_folders(),
            ..FakeTransport::default()
        },
    );

    let draft = api::save_draft(api_message(id.clone()), Vec::new()).unwrap();
    let pushed = harness.wait_for_draft_append(&id).await;

    // Discard while offline: the local row is gone, the server copy is not.
    harness.factory.fail_imap(id.clone());
    api::discard_draft(&draft).unwrap();

    // Back online, but the provider refuses deletions: the tombstone stays
    // queued, and the pull still sees the copy in the Drafts folder. It must
    // not read that lag as "a draft to import".
    let mut online = pushed.clone();
    online.fail_delete = true;
    online.search_results_by_folder = [(
        "Drafts".to_string(),
        pushed
            .messages
            .get("Drafts")
            .map(|messages| messages.iter().map(|message| message.uid).collect())
            .unwrap_or_default(),
    )]
    .into_iter()
    .collect();
    harness.factory.add_transport(id.clone(), online);
    harness.factory.succeed_imap(&id);

    api::sync_all().await.unwrap();

    assert!(
        api::list_drafts().unwrap().is_empty(),
        "a discarded draft whose server delete has not drained yet must not \
         be re-imported by the pull"
    );
}

#[tokio::test]
async fn sending_a_synced_draft_removes_its_server_copy() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    // The fake server "holds" the pushed draft copy in Drafts at UID 3.
    harness.factory.add_transport(
        id.clone(),
        FakeTransport {
            folders: draft_folders(),
            search_results_by_folder: [("Drafts".to_string(), vec![Uid(3)])].into_iter().collect(),
            ..FakeTransport::default()
        },
    );

    let draft = api::save_draft(api_message(id.clone()), Vec::new()).unwrap();
    harness.wait_for_draft_append(&id).await;

    let outcome = api::send_draft(
        &draft,
        api_message(id.clone()),
        api::draft_attachments(&draft).unwrap(),
    )
    .await
    .unwrap();
    assert!(!outcome.queued);
    assert_eq!(
        harness.factory.sent_raw().len(),
        1,
        "the draft is delivered"
    );

    // Delivery finalization appends the Sent copy and removes the now-obsolete
    // server draft copy.
    let transport = harness.wait_for_draft_delete(&id).await;
    assert!(
        transport
            .append_calls
            .iter()
            .any(|(folder, _, _)| folder == "Sent"),
        "the Sent copy is appended: {:?}",
        transport
            .append_calls
            .iter()
            .map(|(f, _, _)| f)
            .collect::<Vec<_>>()
    );
    assert!(
        transport
            .delete_calls
            .iter()
            .any(|(folder, uids)| folder == "Drafts" && uids.contains(&Uid(3))),
        "the server draft copy is removed after the send: {:?}",
        transport.delete_calls
    );

    let entry = harness.store().outbox_items(Some(&id)).unwrap().remove(0);
    assert_eq!(entry.state, OutboxState::Sent);
    assert!(api::list_drafts().unwrap().is_empty());
}

#[tokio::test]
async fn offline_draft_saves_queue_and_push_on_reconnect() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    harness.add_transport(&id);
    harness.factory.fail_imap(id.clone());

    let _draft = api::save_draft(api_message(id.clone()), Vec::new()).unwrap();

    // The push cannot run while the server is unreachable. With IMAP down no
    // APPEND can happen at all, and the row keeps owing its push.
    let transport = harness.factory.transport(&id).await.unwrap();
    assert!(
        transport.append_calls.is_empty(),
        "nothing is appended while offline"
    );
    let entry = harness.store().outbox_items(Some(&id)).unwrap().remove(0);
    assert_eq!(entry.draft.state, Some(DraftSyncState::PendingPush));

    // Reconnect: the next sync pass pushes the draft through the same
    // scheduler gate and outbox machinery as queued mail.
    harness.factory.succeed_imap(&id);
    api::sync_account(&id).await.unwrap();

    let transport = harness.factory.transport(&id).await.unwrap();
    assert!(
        transport
            .append_calls
            .iter()
            .any(|(folder, _, _)| folder == "Drafts"),
        "the queued push lands on reconnect: {:?}",
        transport
            .append_calls
            .iter()
            .map(|(f, _, _)| f)
            .collect::<Vec<_>>()
    );
    let entry = harness.store().outbox_items(Some(&id)).unwrap().remove(0);
    assert_eq!(entry.draft.state, Some(DraftSyncState::Synced));
}

#[tokio::test]
async fn an_uncertain_send_never_pushes_or_deletes_drafts() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    harness.factory.add_transport(
        id.clone(),
        FakeTransport {
            folders: draft_folders(),
            search_results_by_folder: [("Drafts".to_string(), vec![Uid(9)])].into_iter().collect(),
            ..FakeTransport::default()
        },
    );

    // A pushed draft that is then handed to the send path and interrupted
    // mid-submission becomes Uncertain, exactly like any other send.
    let draft = api::save_draft(api_message(id.clone()), Vec::new()).unwrap();
    harness.wait_for_draft_append(&id).await;
    let pushes = harness
        .factory
        .transport(&id)
        .await
        .unwrap()
        .append_calls
        .len();
    harness
        .store()
        .set_outbox_state(&draft, OutboxState::Sending, None)
        .unwrap();

    // Two full sync passes over the Uncertain row.
    api::sync_all().await.unwrap();
    api::sync_all().await.unwrap();

    let entry = harness.store().outbox_items(Some(&id)).unwrap().remove(0);
    assert_eq!(entry.state, OutboxState::Uncertain);
    let transport = harness.factory.transport(&id).await.unwrap();
    assert_eq!(
        transport.append_calls.len(),
        pushes,
        "no draft push is keyed off an Uncertain send"
    );
    assert!(
        transport.delete_calls.is_empty(),
        "no draft delete is keyed off an Uncertain send: {:?}",
        transport.delete_calls
    );
}

// ---------------------------------------------------------------------------
// Draft pull — two-way merge
// ---------------------------------------------------------------------------

/// A draft as a webmail client would have stored it on the server: complete
/// RFC 5322 bytes with their own Date and Message-ID headers, and a plain-text
/// body with no trailing newline (the shape pige's own MIME builder renders).
fn webmail_draft(message_id: &str, date: &str, subject: &str, body: &str) -> Vec<u8> {
    format!(
        "From: Ada Lovelace <ada@example.com>\r\n\
         To: Charles Babbage <charles@example.com>\r\n\
         Subject: {subject}\r\n\
         Date: {date}\r\n\
         Message-ID: {message_id}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         \r\n\
         {body}"
    )
    .into_bytes()
}

/// A draft as a webmail client would have stored it, carrying one attachment
/// part in the MIME tree.
fn webmail_draft_with_attachment(
    message_id: &str,
    date: &str,
    subject: &str,
    body: &str,
    filename: &str,
    bytes: &[u8],
) -> Vec<u8> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    format!(
        "From: Ada Lovelace <ada@example.com>\r\n\
         To: Charles Babbage <charles@example.com>\r\n\
         Subject: {subject}\r\n\
         Date: {date}\r\n\
         Message-ID: {message_id}\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"draft-boundary\"\r\n\
         \r\n\
         --draft-boundary\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         \r\n\
         {body}\r\n\
         --draft-boundary\r\n\
         Content-Type: text/plain; name=\"{filename}\"\r\n\
         Content-Disposition: attachment; filename=\"{filename}\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         {encoded}\r\n\
         --draft-boundary--\r\n"
    )
    .into_bytes()
}

/// The server-side copy of one draft: headers derive from the same bytes the
/// body fetch returns, exactly like a real IMAP folder.
fn server_draft(uid: Uid, raw: &[u8]) -> (Uid, RemoteMessage, Vec<u8>) {
    (
        uid,
        RemoteMessage {
            uid,
            header: parse_header_block(raw).expect("draft header block"),
            flags: Flags {
                seen: true,
                draft: true,
                ..Flags::default()
            },
            size: raw.len() as u32,
        },
        raw.to_vec(),
    )
}

/// A transport holding the given drafts in its Drafts folder, searchable by
/// Message-ID like the real server the draft adapter drives.
fn drafts_transport(drafts: Vec<(Uid, RemoteMessage, Vec<u8>)>) -> FakeTransport {
    let mut messages = HashMap::new();
    let mut bodies = HashMap::new();
    let mut search: Vec<Uid> = Vec::new();
    for (uid, message, body) in drafts {
        search.push(uid);
        bodies.insert(uid, body);
        messages.push_message(message);
    }
    FakeTransport {
        folders: draft_folders(),
        messages,
        bodies: HashMap::from([("Drafts".to_string(), bodies)]),
        search_results_by_folder: HashMap::from([("Drafts".to_string(), search)]),
        ..FakeTransport::default()
    }
}

fn pull_context(account: &Account) -> OperationContext {
    OperationContext::with_timeout(account.id.clone(), 0, Duration::from_secs(10))
}

#[tokio::test]
async fn a_server_draft_pige_has_never_seen_is_imported_as_a_local_draft() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    let account = account();
    seed_account(&store);

    let raw = webmail_draft(
        "<webmail-1@example.com>",
        "Mon, 23 Nov 2026 10:00:00 +0000",
        "Written in webmail",
        "Server side body.",
    );
    let factory = Arc::new(FakeTransportFactory::default());
    factory.add_transport(
        account.id.clone(),
        drafts_transport(vec![server_draft(Uid(4), &raw)]),
    );

    let mut service = ImapDrafts::new(factory, account.clone());
    let report = pull_drafts(&store, &account, &mut service, &pull_context(&account))
        .await
        .expect("pull");
    assert_eq!(report.imported, 1);
    assert_eq!(report.updated, 0);
    assert_eq!(report.removed, 0);

    let rows = drafts(&store, Some(&account.id)).unwrap();
    assert_eq!(rows.len(), 1);
    let entry = &rows[0];
    assert_eq!(entry.state, OutboxState::Draft);
    assert_eq!(entry.message.subject, "Written in webmail");
    assert_eq!(entry.message.body, "Server side body.");
    assert_eq!(
        entry.message.to,
        vec![Address::new(
            Some("Charles Babbage".to_string()),
            "charles@example.com"
        )]
    );
    // The imported row is already synced: it came from the server, so it must
    // never be pushed back.
    assert_eq!(entry.draft.state, Some(DraftSyncState::Synced));
    assert!(!entry.draft.needs_push());
    assert_eq!(
        entry.draft.remote_id.as_deref(),
        Some("<webmail-1@example.com>")
    );
    assert_eq!(entry.draft.remote_folder.as_deref(), Some("Drafts"));
    let listed = parse_header_block(&raw).unwrap();
    assert_eq!(entry.draft.provider_updated_at, Some(listed.date));
    assert_eq!(entry.raw.as_deref(), Some(raw.as_slice()));
}

#[tokio::test]
async fn a_newer_server_copy_is_pulled_over_a_synced_draft() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    let account = account();
    seed_account(&store);

    // A pushed draft: the row is synced and remembers the provider identity
    // and the timestamp the server reported for its copy.
    let raw1 = webmail_draft(
        "<draft-1@example.com>",
        "Mon, 23 Nov 2026 10:00:00 +0000",
        "Original subject",
        "Local body.",
    );
    let id = save_draft(&store, message("Original subject")).unwrap();
    store.set_outbox_raw(&id, &raw1).unwrap();
    let factory = Arc::new(FakeTransportFactory::default());
    // The push needs a reachable Drafts folder; the newer webmail copy is
    // scripted after the push has landed.
    factory.add_transport(
        account.id.clone(),
        FakeTransport {
            folders: draft_folders(),
            ..FakeTransport::default()
        },
    );
    let mut service = ImapDrafts::new(factory.clone(), account.clone());
    let ctx = pull_context(&account);
    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert!(
        push_draft(&store, &account, &mut service, &entry, &ctx)
            .await
            .unwrap()
    );
    let pushed = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(pushed.draft.state, Some(DraftSyncState::Synced));

    // The webmail copy is edited: same Message-ID, newer Date, new content.
    let raw2 = webmail_draft(
        "<draft-1@example.com>",
        "Tue, 24 Nov 2026 11:00:00 +0000",
        "Edited in webmail",
        "Newer server body.",
    );
    factory.add_transport(
        account.id.clone(),
        drafts_transport(vec![server_draft(Uid(9), &raw2)]),
    );

    let report = pull_drafts(&store, &account, &mut service, &ctx)
        .await
        .expect("pull");
    assert_eq!(report.updated, 1);
    assert_eq!(report.imported, 0);

    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(entry.message.subject, "Edited in webmail");
    assert_eq!(entry.message.body, "Newer server body.");
    assert_eq!(entry.raw.as_deref(), Some(raw2.as_slice()));
    // The row stays synced: the pulled copy must never be pushed straight
    // back.
    assert_eq!(entry.draft.state, Some(DraftSyncState::Synced));
    assert!(!entry.draft.needs_push());
    assert_eq!(
        entry.draft.provider_updated_at,
        Some(parse_header_block(&raw2).unwrap().date),
        "the provider timestamp is what ordered this merge"
    );
}

#[tokio::test]
async fn a_dirty_local_draft_wins_over_a_newer_server_copy() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    let account = account();
    seed_account(&store);

    // A pushed draft that was then edited locally: the row is dirty and owes
    // the provider a replace.
    let raw1 = webmail_draft(
        "<draft-1@example.com>",
        "Mon, 23 Nov 2026 10:00:00 +0000",
        "Original subject",
        "Local body.",
    );
    let id = save_draft(&store, message("Original subject")).unwrap();
    store.set_outbox_raw(&id, &raw1).unwrap();
    let factory = Arc::new(FakeTransportFactory::default());
    factory.add_transport(
        account.id.clone(),
        FakeTransport {
            folders: draft_folders(),
            ..FakeTransport::default()
        },
    );
    let mut service = ImapDrafts::new(factory.clone(), account.clone());
    let ctx = pull_context(&account);
    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert!(
        push_draft(&store, &account, &mut service, &entry, &ctx)
            .await
            .unwrap()
    );
    let mut edited = message("Edited locally");
    edited.body = "Local edit wins.".to_string();
    update_draft(&store, &id, &edited).unwrap();
    assert_eq!(
        outbox_entry(&store, &id).unwrap().unwrap().draft.state,
        Some(DraftSyncState::Dirty)
    );

    // The webmail copy was also edited, and its Date is newer than the
    // locally pushed copy's.
    let raw2 = webmail_draft(
        "<draft-1@example.com>",
        "Tue, 24 Nov 2026 11:00:00 +0000",
        "Edited in webmail",
        "Server edit.",
    );
    factory.add_transport(
        account.id.clone(),
        drafts_transport(vec![server_draft(Uid(9), &raw2)]),
    );

    let report = pull_drafts(&store, &account, &mut service, &ctx)
        .await
        .expect("pull");
    assert_eq!(report.updated, 0);
    assert_eq!(report.imported, 0);

    // The local edit stands, and the row still owes its push.
    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(entry.message.subject, "Edited locally");
    assert_eq!(entry.message.body, "Local edit wins.");
    assert_eq!(entry.draft.state, Some(DraftSyncState::Dirty));
}

#[tokio::test]
async fn a_push_finishing_over_a_newer_edit_never_marks_it_synced() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    let account = account();
    seed_account(&store);

    // A pushed draft, then an edit. The push that was still in flight when
    // the edit landed holds the pre-edit view; completing it must not mark
    // the row synced over the edit, or the edit is swallowed for good (the
    // provider timestamp would match the listing and no pull corrects it).
    let raw1 = webmail_draft(
        "<draft-race@example.com>",
        "Mon, 23 Nov 2026 10:00:00 +0000",
        "Before the edit",
        "Stale body.",
    );
    let id = save_draft(&store, message("Before the edit")).unwrap();
    store.set_outbox_raw(&id, &raw1).unwrap();
    store
        .set_outbox_draft_synced(&id, "<draft-race@example.com>", "Drafts", None)
        .unwrap();
    let stale = outbox_entry(&store, &id).unwrap().unwrap();

    let mut edited = message("After the edit");
    edited.body = "Newer local body.".to_string();
    update_draft(&store, &id, &edited).unwrap();
    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(entry.draft.state, Some(DraftSyncState::Dirty));

    let factory = Arc::new(FakeTransportFactory::default());
    factory.add_transport(
        account.id.clone(),
        FakeTransport {
            folders: draft_folders(),
            search_results_by_folder: [("Drafts".to_string(), vec![Uid(2)])].into_iter().collect(),
            ..FakeTransport::default()
        },
    );
    let mut service = ImapDrafts::new(factory, account.clone());
    let ctx = pull_context(&account);

    // The in-flight push (stale view) replaces the server copy with the old
    // content — but the row now holds newer content, so the completion mark
    // must refuse.
    assert!(
        !push_draft(&store, &account, &mut service, &stale, &ctx)
            .await
            .unwrap(),
        "a push over a newer edit reports the row as still owing a push"
    );
    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(entry.draft.state, Some(DraftSyncState::Dirty));
    assert_eq!(entry.message.subject, "After the edit");
    assert!(
        entry.draft.provider_updated_at.is_none(),
        "the refused push must not stamp its provider timestamp on the row"
    );

    // The next pass pushes the current content and the row settles.
    let current = outbox_entry(&store, &id).unwrap().unwrap();
    assert!(
        push_draft(&store, &account, &mut service, &current, &ctx)
            .await
            .unwrap()
    );
    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(entry.draft.state, Some(DraftSyncState::Synced));
    assert!(!entry.draft.needs_push());
}

#[tokio::test]
async fn a_server_deleted_draft_removes_its_local_row() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    let account = account();
    seed_account(&store);

    // Two local drafts: one pushed and synced, one saved offline and never
    // pushed. The server's Drafts folder holds neither of them.
    let synced_raw = webmail_draft(
        "<draft-1@example.com>",
        "Mon, 23 Nov 2026 10:00:00 +0000",
        "Discarded in webmail",
        "Gone on the server.",
    );
    let synced = save_draft(&store, message("Discarded in webmail")).unwrap();
    store.set_outbox_raw(&synced, &synced_raw).unwrap();
    store
        .set_outbox_draft_synced(
            &synced,
            "<draft-1@example.com>",
            "Drafts",
            Some(parse_header_block(&synced_raw).unwrap().date),
        )
        .unwrap();
    let pending = save_draft(&store, message("Never pushed")).unwrap();

    // An empty Drafts folder: the listing is the authority for what exists.
    let factory = Arc::new(FakeTransportFactory::default());
    factory.add_transport(
        account.id.clone(),
        FakeTransport {
            folders: draft_folders(),
            ..FakeTransport::default()
        },
    );
    let mut service = ImapDrafts::new(factory, account.clone());

    let report = pull_drafts(&store, &account, &mut service, &pull_context(&account))
        .await
        .expect("pull");
    assert_eq!(report.removed, 1);

    // The server-deleted draft is gone locally; the never-pushed draft
    // survives — its provider copy was never the authority.
    assert!(outbox_entry(&store, &synced).unwrap().is_none());
    assert!(outbox_entry(&store, &pending).unwrap().is_some());
}

#[tokio::test]
async fn a_server_draft_dedups_against_a_locally_created_draft() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    let account = account();
    seed_account(&store);

    // A locally created draft that has never been pushed (saved offline), and
    // a server draft carrying the same Message-ID — the push may have landed
    // on the server without the local state recording it.
    let raw = webmail_draft(
        "<draft-1@example.com>",
        "Mon, 23 Nov 2026 10:00:00 +0000",
        "Saved offline",
        "Locally created.",
    );
    let mut local = message("Saved offline");
    local.body = "Locally created.".to_string();
    let id = save_draft(&store, local).unwrap();
    store.set_outbox_raw(&id, &raw).unwrap();

    let server_copy = webmail_draft(
        "<draft-1@example.com>",
        "Tue, 24 Nov 2026 11:00:00 +0000",
        "Saved offline",
        "Server side content.",
    );
    let factory = Arc::new(FakeTransportFactory::default());
    factory.add_transport(
        account.id.clone(),
        drafts_transport(vec![server_draft(Uid(9), &server_copy)]),
    );
    let mut service = ImapDrafts::new(factory, account.clone());

    let report = pull_drafts(&store, &account, &mut service, &pull_context(&account))
        .await
        .expect("pull");

    // One draft, one row: the local row is the same draft, so nothing is
    // imported and the local copy (still owing its push) is not overwritten.
    assert_eq!(report.imported, 0);
    assert_eq!(report.updated, 0);
    let rows = drafts(&store, Some(&account.id)).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, id);
    assert_eq!(rows[0].message.body, "Locally created.");
    assert_eq!(rows[0].draft.state, Some(DraftSyncState::PendingPush));
}

#[tokio::test]
async fn pulling_a_just_pushed_draft_leaves_it_synced() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    let account = account();
    seed_account(&store);

    // A draft pushed to the server's Drafts folder.
    let id = save_draft(&store, message("Echo check")).unwrap();
    let factory = Arc::new(FakeTransportFactory::default());
    factory.add_transport(
        account.id.clone(),
        FakeTransport {
            folders: draft_folders(),
            ..FakeTransport::default()
        },
    );
    let mut service = ImapDrafts::new(factory.clone(), account.clone());
    let ctx = pull_context(&account);
    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert!(
        push_draft(&store, &account, &mut service, &entry, &ctx)
            .await
            .unwrap()
    );
    assert_eq!(
        outbox_entry(&store, &id).unwrap().unwrap().draft.state,
        Some(DraftSyncState::Synced)
    );

    // A pull pass over the same server state — the folder now holds the copy
    // the push just wrote. The merge must recognise the row's own copy by
    // Message-ID, leave it synced, and fetch nothing.
    let report = pull_drafts(&store, &account, &mut service, &ctx)
        .await
        .expect("pull");
    assert_eq!(report.imported, 0, "the pushed draft must not re-import");
    assert_eq!(
        report.updated, 0,
        "the pushed draft is not newer than itself"
    );
    assert_eq!(report.removed, 0, "the pushed draft must not be removed");
    let entry = outbox_entry(&store, &id).unwrap().unwrap();
    assert_eq!(entry.draft.state, Some(DraftSyncState::Synced));

    // And the next push pass has nothing to do: no echo.
    let appends = factory
        .transport(&account.id)
        .await
        .unwrap()
        .append_calls
        .len();
    assert!(
        flush_draft_pushes(&store, &account, &mut service, &ctx)
            .await
            .unwrap()
            == 0
    );
    assert_eq!(
        factory
            .transport(&account.id)
            .await
            .unwrap()
            .append_calls
            .len(),
        appends,
        "a pulled-over synced row must not be pushed again"
    );
}

/// The account-sync pass pulls the provider's Drafts store: a draft created in
/// webmail lands in pige's draft list already synced, opens with the server
/// content, edits push back over the same server copy, and it sends through
/// the normal path.
#[tokio::test]
async fn a_webmail_draft_appears_in_the_draft_list_and_can_be_opened_edited_and_sent() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;

    // The server holds a draft pige has never seen.
    let raw = webmail_draft(
        "<webmail-9@example.com>",
        "Mon, 23 Nov 2026 10:00:00 +0000",
        "From webmail",
        "Server side body.",
    );
    harness.factory.add_transport(
        id.clone(),
        drafts_transport(vec![server_draft(Uid(11), &raw)]),
    );

    api::sync_account(&id).await.unwrap();

    let drafts = api::list_drafts().unwrap();
    assert_eq!(drafts.len(), 1);
    let draft_id = drafts[0].id.clone();
    let opened = api::draft(&draft_id).unwrap().unwrap();
    assert_eq!(opened.message.subject, "From webmail");
    assert_eq!(opened.message.body, "Server side body.");
    assert_eq!(opened.draft.state, Some(DraftSyncState::Synced));

    // An edit pushes back over the same server copy: the imported identity is
    // replaced, never duplicated.
    let mut edited = api_message(id.clone());
    edited.subject = "Edited in pige".to_string();
    api::update_draft(
        &draft_id,
        edited,
        api::draft_attachments(&draft_id).unwrap(),
    )
    .unwrap();
    harness.wait_for_draft_appends(&id, 1).await;
    let transport = harness.factory.transport(&id).await.unwrap();
    assert_eq!(
        raw_message_id(&transport.append_calls[0].1).as_deref(),
        Some("<webmail-9@example.com>"),
        "the push replaces the imported draft's Message-ID"
    );

    // Sending goes through the normal path.
    let mut sending = api_message(id.clone());
    sending.subject = "Edited in pige".to_string();
    let outcome = api::send_draft(
        &draft_id,
        sending,
        api::draft_attachments(&draft_id).unwrap(),
    )
    .await
    .unwrap();
    assert!(!outcome.queued);
    assert_eq!(harness.factory.sent_raw().len(), 1);
}

/// A sync pass over a synced draft — whose copy sits in the Drafts folder the
/// pull just listed — must leave it synced: no dirty flip, no second append,
/// no push/pull echo.
#[tokio::test]
async fn a_sync_pass_never_repushes_a_draft_it_pulled_over() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    harness.add_transport(&id);

    let _draft = api::save_draft(api_message(id.clone()), Vec::new()).unwrap();
    harness.wait_for_draft_append(&id).await;
    let appends = harness
        .factory
        .transport(&id)
        .await
        .unwrap()
        .append_calls
        .len();

    api::sync_account(&id).await.unwrap();
    api::sync_account(&id).await.unwrap();

    let entry = harness.store().outbox_items(Some(&id)).unwrap().remove(0);
    assert_eq!(entry.draft.state, Some(DraftSyncState::Synced));
    assert_eq!(
        harness
            .factory
            .transport(&id)
            .await
            .unwrap()
            .append_calls
            .len(),
        appends,
        "the synced draft is never pushed again by a pull pass"
    );
}

/// The Message-ID dedup holds within a single listing too: a server holding
/// two copies of the same draft (a replace interrupted between append and
/// delete) imports exactly one local row.
#[tokio::test]
async fn duplicate_server_copies_of_one_draft_import_one_row() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir);
    let account = account();
    seed_account(&store);

    let raw = webmail_draft(
        "<draft-1@example.com>",
        "Mon, 23 Nov 2026 10:00:00 +0000",
        "Duplicated on the server",
        "One draft, two copies.",
    );
    let factory = Arc::new(FakeTransportFactory::default());
    factory.add_transport(
        account.id.clone(),
        drafts_transport(vec![server_draft(Uid(4), &raw), server_draft(Uid(5), &raw)]),
    );
    let mut service = ImapDrafts::new(factory, account.clone());

    let report = pull_drafts(&store, &account, &mut service, &pull_context(&account))
        .await
        .expect("pull");
    assert_eq!(report.imported, 1);
    assert_eq!(drafts(&store, Some(&account.id)).unwrap().len(), 1);
}

/// A webmail draft that carries attachments must not lose them: the import
/// stores structured parts, sending delivers them, and an edit keeps them in
/// the pushed copy.
#[tokio::test]
async fn a_webmail_draft_with_attachments_imports_and_sends_them() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    let raw = webmail_draft_with_attachment(
        "<draft-att@example.com>",
        "Mon, 23 Nov 2026 10:00:00 +0000",
        "Draft with a file",
        "See attached.",
        "report.txt",
        b"attachment bytes",
    );
    harness.factory.add_transport(
        id.clone(),
        drafts_transport(vec![server_draft(Uid(4), &raw)]),
    );

    api::sync_all().await.unwrap();
    let imported = {
        let mut rows = api::list_drafts().unwrap();
        assert_eq!(rows.len(), 1, "the webmail draft is imported");
        rows.remove(0)
    };

    // The attachment survives the import as a structured part.
    let store = harness.store();
    let parts = store.outbox_parts(&imported.id).unwrap();
    assert_eq!(parts.len(), 1, "the imported draft keeps its parts");
    assert_eq!(parts[0].filename, "report.txt");
    assert_eq!(parts[0].bytes, b"attachment bytes");

    // Sending the draft delivers the attachment with it.
    let outcome = api::send_draft(
        &imported.id,
        imported.message.clone(),
        api::draft_attachments(&imported.id).unwrap(),
    )
    .await
    .unwrap();
    assert!(!outcome.queued, "the fake transport delivers immediately");
    let sent = harness.factory.sent_raw();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0]
            .windows(b"attachment bytes".len())
            .any(|w| w == b"attachment bytes"),
        "the delivered mail carries the draft's attachment"
    );
}

#[tokio::test]
async fn editing_an_imported_draft_keeps_its_attachments() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    let raw = webmail_draft_with_attachment(
        "<draft-att@example.com>",
        "Mon, 23 Nov 2026 10:00:00 +0000",
        "Draft with a file",
        "See attached.",
        "report.txt",
        b"attachment bytes",
    );
    harness.factory.add_transport(
        id.clone(),
        drafts_transport(vec![server_draft(Uid(4), &raw)]),
    );

    api::sync_all().await.unwrap();
    let imported = {
        let mut rows = api::list_drafts().unwrap();
        assert_eq!(rows.len(), 1);
        rows.remove(0)
    };

    // An edit rebuilds the draft bytes around the same Message-ID — and must
    // rebuild them *with* the stored attachment parts, or the next push would
    // replace the server copy with one that silently lost the file.
    let mut edited = imported.message.clone();
    edited.body = "Edited body.".to_string();
    api::update_draft(
        &imported.id,
        edited,
        api::draft_attachments(&imported.id).unwrap(),
    )
    .unwrap();
    // The imported copy came from the fixture (no append); the edit's push is
    // the replace that must still carry the attachment.
    let transport = harness.wait_for_draft_appends(&id, 1).await;
    let pushed = &transport.append_calls.last().expect("the push").1;
    assert!(
        pushed
            .windows(b"attachment bytes".len())
            .any(|window| window == b"attachment bytes"),
        "the pushed copy still carries the attachment"
    );
}

#[tokio::test]
async fn api_drafts_round_trip_and_appear_in_the_snapshot() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;

    let draft = api::save_draft(api_message(id.clone()), Vec::new()).unwrap();
    let snapshot = api::snapshot();
    assert_eq!(snapshot.drafts.len(), 1);
    assert_eq!(snapshot.drafts[0].id, draft);
    assert_eq!(snapshot.drafts[0].state, OutboxState::Draft);
    assert_eq!(api::list_drafts().unwrap().len(), 1);
    assert_eq!(api::draft(&draft).unwrap().unwrap().id, draft);

    let mut edited = api_message(id);
    edited.subject = "Edited".to_string();
    api::update_draft(&draft, edited, api::draft_attachments(&draft).unwrap()).unwrap();
    assert_eq!(
        api::draft(&draft).unwrap().unwrap().message.subject,
        "Edited"
    );

    let snapshot = api::discard_draft(&draft).unwrap();
    assert!(snapshot.drafts.is_empty());
    assert!(api::draft(&draft).unwrap().is_none());
}

/// Files attached while composing travel with the draft: they are saved, come
/// back when the draft reopens, drop out when the user removes them, and only
/// the kept ones are delivered.
#[tokio::test]
async fn composed_attachments_survive_save_edit_and_send() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;

    let keep = api::outgoing_attachment("keep-me.txt", b"kept payload".to_vec());
    let drop = api::outgoing_attachment("drop-me.txt", b"dropped payload".to_vec());
    assert_eq!(keep.content_type, "text/plain");

    let draft = api::save_draft(api_message(id.clone()), vec![keep.clone(), drop.clone()]).unwrap();
    let saved = api::draft_attachments(&draft).unwrap();
    assert_eq!(
        saved
            .iter()
            .map(|part| part.filename.as_str())
            .collect::<Vec<_>>(),
        ["keep-me.txt", "drop-me.txt"],
        "a reopened draft gets its files back, in order"
    );
    assert_eq!(saved[0].bytes, b"kept payload");

    // The user removes one file and saves again.
    api::update_draft(&draft, api_message(id.clone()), vec![keep.clone()]).unwrap();
    let saved = api::draft_attachments(&draft).unwrap();
    assert_eq!(saved.len(), 1, "the removed file is gone from the draft");
    assert_eq!(saved[0].filename, "keep-me.txt");

    let outcome = api::send_draft(&draft, api_message(id.clone()), saved)
        .await
        .unwrap();
    assert!(!outcome.queued);
    let sent = harness.factory.sent_raw();
    assert_eq!(sent.len(), 1);
    let text = String::from_utf8_lossy(&sent[0]);
    assert!(text.contains("keep-me.txt"), "the kept file is delivered");
    assert!(!text.contains("drop-me.txt"), "the removed file is not");
}

#[tokio::test]
async fn a_new_message_sends_its_attachments() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    let file = api::outgoing_attachment("../../etc/invoice.pdf", b"%PDF-1.4".to_vec());
    assert_eq!(
        file.filename, "invoice.pdf",
        "the name is one safe component"
    );
    assert_eq!(file.content_type, "application/pdf");

    let outcome = api::send_mail(api_message(id.clone()), vec![file])
        .await
        .unwrap();
    assert!(!outcome.queued);
    let sent = harness.factory.sent_raw();
    assert!(String::from_utf8_lossy(&sent[0]).contains("invoice.pdf"));
}

#[tokio::test]
async fn an_oversized_attachment_is_refused_before_anything_is_saved() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let id = harness.add_account().await;
    let big = api::outgoing_attachment("big.bin", vec![0u8; 26 * 1024 * 1024]);

    let error = api::save_draft(api_message(id.clone()), vec![big]).expect_err("over the cap");
    assert!(
        error.contains("too large") || error.contains("limit"),
        "{error}"
    );
    assert!(
        api::list_drafts().unwrap().is_empty(),
        "no half-saved draft"
    );
}

#[tokio::test]
async fn attaching_a_file_checks_its_size_before_reading_it() {
    let directory = std::env::temp_dir().join(format!("pige-attach-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let small = directory.join("notes.csv");
    std::fs::write(&small, b"a,b\n1,2\n").unwrap();
    let part = api::attachment_from_file(&small).await.unwrap();
    assert_eq!(part.filename, "notes.csv");
    assert_eq!(part.content_type, "text/csv");
    assert_eq!(part.bytes, b"a,b\n1,2\n");

    // A sparse 26 MiB file: refused from its metadata, never read.
    let huge = directory.join("huge.bin");
    std::fs::File::create(&huge)
        .unwrap()
        .set_len(26 * 1024 * 1024)
        .unwrap();
    let error = api::attachment_from_file(&huge).await.unwrap_err();
    assert!(error.contains("25 MB"), "{error}");

    let missing = api::attachment_from_file(&directory.join("gone.txt"))
        .await
        .unwrap_err();
    assert!(missing.contains("gone.txt"), "{missing}");
    let folder = api::attachment_from_file(&directory).await.unwrap_err();
    assert!(folder.contains("not a regular file"), "{folder}");
    let _ = std::fs::remove_dir_all(&directory);
}

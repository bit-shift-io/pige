//! In-memory platform adapters for tests and for a desktop shell running
//! without a keychain. They store everything in process; nothing touches disk.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio::sync::Semaphore;

use crate::account::{Account, AccountId};
use crate::mail::Address;
use crate::sync::NewMailSummary;
use crate::transport::{
    Capabilities, FakeTransport, FlagOp, FolderState, MailTransport, RemoteFolder, RemoteMessage,
    SendError, SmtpSender, TransportError, UidRange,
};

use super::{
    BackupStore, CredentialStore, CredentialsUnavailable, Notifier, Opener, Result,
    TransportFactory,
};

/// In-memory password store.
#[derive(Default)]
pub struct FakeCredentials {
    secrets: Mutex<HashMap<AccountId, String>>,
    session: Mutex<HashMap<AccountId, String>>,
    session_only: Mutex<HashSet<AccountId>>,
    deleted: Mutex<Vec<AccountId>>,
    fail_next_set: AtomicBool,
    /// Accounts whose next persistent `set` call fails once. Unlike
    /// [`Self::fail_set`], the write that follows (a rollback restore) succeeds.
    fail_next_set_for: Mutex<HashSet<AccountId>>,
    /// Accounts whose next (and every subsequent) persistent `set` call fails.
    /// Used by lifecycle recovery tests to fail both a new active write and the
    /// rollback that would otherwise follow it.
    fail_set: Mutex<HashSet<AccountId>>,
    fail_delete: AtomicBool,
    unavailable: AtomicBool,
}

/// Redacting `Debug`: the store holds plaintext secrets, so only account counts
/// are printable.
impl std::fmt::Debug for FakeCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FakeCredentials")
            .field("secrets", &self.secrets.lock().unwrap().len())
            .field("session", &self.session.lock().unwrap().len())
            .finish()
    }
}

impl FakeCredentials {
    pub fn new() -> Self {
        Self::default()
    }

    /// Convenience for tests that inspect what was persisted, including the
    /// session-only fallback.
    pub fn secret(&self, id: &AccountId) -> Option<String> {
        if let Some(secret) = self.secrets.lock().unwrap().get(id).cloned() {
            return Some(secret);
        }
        self.session.lock().unwrap().get(id).cloned()
    }

    /// The persistent half of the fake store, ignoring any session fallback.
    /// Tests use this to prove an unreachable keyring was not silently
    /// reported as deleted.
    pub fn persistent_secret(&self, id: &AccountId) -> Option<String> {
        self.secrets.lock().unwrap().get(id).cloned()
    }

    /// Make the next `set` call fail.
    pub fn fail_next_set(&self) {
        self.fail_next_set.store(true, Ordering::SeqCst);
    }

    /// Make only the next persistent `set` call for `id` fail. A subsequent
    /// rollback restore for the same account still succeeds.
    pub fn fail_next_set_for(&self, id: &AccountId) {
        self.fail_next_set_for.lock().unwrap().insert(id.clone());
    }

    /// Make every persistent `set` call for `id` fail until
    /// [`Self::allow_set_for`] is called. A lifecycle recovery test uses this so
    /// the new active write and the rollback restore both fail.
    pub fn fail_set_for(&self, id: &AccountId) {
        self.fail_set.lock().unwrap().insert(id.clone());
    }

    /// Stop failing persistent `set` calls for `id`.
    pub fn allow_set_for(&self, id: &AccountId) {
        self.fail_set.lock().unwrap().remove(id);
    }

    /// Make every persistent `set`/`get` call report no storage access, as if
    /// Secret Service were not running. Session fallback still works.
    pub fn fail_unavailable(&self) {
        self.unavailable.store(true, Ordering::SeqCst);
    }

    /// Make every `delete` call fail.
    pub fn fail_delete(&self) {
        self.fail_delete.store(true, Ordering::SeqCst);
    }

    /// Stop failing `delete` calls.
    pub fn allow_delete(&self) {
        self.fail_delete.store(false, Ordering::SeqCst);
    }

    pub fn deleted(&self) -> Vec<AccountId> {
        self.deleted.lock().unwrap().clone()
    }

    fn unavailable_error() -> String {
        CredentialsUnavailable("fake Secret Service is not running".to_string()).into_message()
    }
}

impl CredentialStore for FakeCredentials {
    fn get(&self, id: &AccountId) -> Result<Option<String>> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Ok(self.session.lock().unwrap().get(id).cloned());
        }
        if let Some(secret) = self.secrets.lock().unwrap().get(id).cloned() {
            return Ok(Some(secret));
        }
        Ok(self.session.lock().unwrap().get(id).cloned())
    }

    fn get_persistent(&self, id: &AccountId) -> Result<Option<String>> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(Self::unavailable_error());
        }
        Ok(self.secrets.lock().unwrap().get(id).cloned())
    }

    fn set(&self, id: &AccountId, secret: &str) -> Result<()> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(Self::unavailable_error());
        }
        if self.fail_next_set.swap(false, Ordering::SeqCst) {
            return Err("fake credential set failed".to_string());
        }
        if self.fail_next_set_for.lock().unwrap().remove(id) {
            return Err("fake credential set failed for this account".to_string());
        }
        if self.fail_set.lock().unwrap().contains(id) {
            return Err("fake credential set failed for this account".to_string());
        }
        self.secrets
            .lock()
            .unwrap()
            .insert(id.clone(), secret.to_string());
        self.session.lock().unwrap().remove(id);
        self.session_only.lock().unwrap().remove(id);
        Ok(())
    }

    fn delete(&self, id: &AccountId) -> Result<()> {
        self.deleted.lock().unwrap().push(id.clone());
        if self.fail_delete.load(Ordering::SeqCst) {
            return Err("fake credential delete failed".to_string());
        }

        let was_session_only = self.session_only.lock().unwrap().remove(id);
        self.session.lock().unwrap().remove(id);

        if self.unavailable.load(Ordering::SeqCst) {
            if was_session_only {
                return Ok(());
            }
            return Err(Self::unavailable_error());
        }

        self.secrets.lock().unwrap().remove(id);
        Ok(())
    }

    fn set_session(&self, id: &AccountId, secret: &str) -> Result<()> {
        self.session
            .lock()
            .unwrap()
            .insert(id.clone(), secret.to_string());
        // A persistent secret may already exist for this account (for example
        // it was stored by an earlier process). Only mark it session-only when
        // this store knows there is no persistent copy.
        if !self.secrets.lock().unwrap().contains_key(id) {
            self.session_only.lock().unwrap().insert(id.clone());
        }
        Ok(())
    }

    fn set_transient(&self, id: &AccountId, secret: &str) -> Result<()> {
        self.session
            .lock()
            .unwrap()
            .insert(id.clone(), secret.to_string());
        Ok(())
    }

    fn delete_session(&self, id: &AccountId) -> Result<()> {
        self.session.lock().unwrap().remove(id);
        self.session_only.lock().unwrap().remove(id);
        Ok(())
    }
}

/// Records notifications so tests can assert what the platform was asked to
/// post.
#[derive(Debug, Default)]
pub struct FakeNotifier {
    notifications: Mutex<Vec<NewMailSummary>>,
}

impl FakeNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn notifications(&self) -> Vec<NewMailSummary> {
        self.notifications.lock().unwrap().clone()
    }

    pub fn clear(&self) {
        self.notifications.lock().unwrap().clear();
    }
}

impl Notifier for FakeNotifier {
    fn notify(&self, mail: &NewMailSummary) {
        self.notifications.lock().unwrap().push(mail.clone());
    }
}

/// Records file/URL open requests.
#[derive(Debug, Default)]
pub struct FakeOpener {
    files: Mutex<Vec<PathBuf>>,
    urls: Mutex<Vec<String>>,
}

impl FakeOpener {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn opened_files(&self) -> Vec<PathBuf> {
        self.files.lock().unwrap().clone()
    }

    pub fn opened_urls(&self) -> Vec<String> {
        self.urls.lock().unwrap().clone()
    }
}

impl Opener for FakeOpener {
    fn open_file(&self, path: &Path) -> Result<()> {
        self.files.lock().unwrap().push(path.to_path_buf());
        Ok(())
    }

    fn open_url(&self, url: &str) -> Result<()> {
        self.urls.lock().unwrap().push(url.to_string());
        Ok(())
    }
}

/// A transport for one account that always succeeds and records the raw bytes
/// it accepted. The factory shares one log so tests can assert sends after a
/// sync.
#[derive(Debug, Clone, Default)]
pub struct FakeSmtp {
    sent: std::sync::Arc<Mutex<Vec<Vec<u8>>>>,
    /// Receives a permit when a send begins, for deterministic ordering tests.
    started: Option<Arc<Semaphore>>,
    /// When set, the send waits for a permit before returning.
    pause: Option<Arc<Semaphore>>,
}

impl FakeSmtp {
    pub fn sent(&self) -> Vec<Vec<u8>> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait]
impl SmtpSender for FakeSmtp {
    async fn send_raw(
        &mut self,
        _from: &Address,
        _recipients: &[Address],
        raw: &[u8],
    ) -> std::result::Result<(), SendError> {
        if let Some(started) = &self.started {
            started.add_permits(1);
        }
        if let Some(pause) = &self.pause {
            let _permit = pause.acquire().await;
        }
        self.sent.lock().unwrap().push(raw.to_vec());
        Ok(())
    }
}

/// Shared handle to one scripted transport. The factory retains the same
/// instance so tests can inspect recorded calls after a sync.
#[derive(Debug, Clone)]
pub struct FakeTransportHandle(Arc<tokio::sync::Mutex<FakeTransport>>);

#[async_trait]
impl MailTransport for FakeTransportHandle {
    async fn capabilities(&mut self) -> std::result::Result<Capabilities, TransportError> {
        self.0.lock().await.capabilities().await
    }

    async fn list_folders(&mut self) -> std::result::Result<Vec<RemoteFolder>, TransportError> {
        self.0.lock().await.list_folders().await
    }

    async fn select(
        &mut self,
        folder: &RemoteFolder,
    ) -> std::result::Result<FolderState, TransportError> {
        self.0.lock().await.select(folder).await
    }

    async fn fetch_headers(
        &mut self,
        range: UidRange,
    ) -> std::result::Result<Vec<RemoteMessage>, TransportError> {
        self.0.lock().await.fetch_headers(range).await
    }

    async fn list_uids(&mut self) -> std::result::Result<Vec<crate::mail::Uid>, TransportError> {
        self.0.lock().await.list_uids().await
    }

    async fn fetch_learning_headers(
        &mut self,
        uids: &[crate::mail::Uid],
    ) -> std::result::Result<Vec<RemoteMessage>, TransportError> {
        self.0.lock().await.fetch_learning_headers(uids).await
    }

    async fn fetch_texts(
        &mut self,
        uids: &[crate::mail::Uid],
        max_bytes: usize,
    ) -> std::result::Result<Vec<(crate::mail::Uid, String)>, TransportError> {
        self.0.lock().await.fetch_texts(uids, max_bytes).await
    }

    async fn fetch_body(
        &mut self,
        uid: crate::mail::Uid,
    ) -> std::result::Result<Vec<u8>, TransportError> {
        self.0.lock().await.fetch_body(uid).await
    }

    async fn fetch_structure(
        &mut self,
        uid: crate::mail::Uid,
    ) -> std::result::Result<Option<crate::transport::MessageStructure>, TransportError> {
        self.0.lock().await.fetch_structure(uid).await
    }

    async fn fetch_sections(
        &mut self,
        uid: crate::mail::Uid,
        sections: &[String],
    ) -> std::result::Result<Vec<(String, Vec<u8>)>, TransportError> {
        self.0.lock().await.fetch_sections(uid, sections).await
    }

    async fn fetch_flags(
        &mut self,
        uids: &[crate::mail::Uid],
    ) -> std::result::Result<Vec<(crate::mail::Uid, crate::mail::Flags)>, TransportError> {
        self.0.lock().await.fetch_flags(uids).await
    }

    async fn search(
        &mut self,
        query: &str,
    ) -> std::result::Result<Vec<crate::mail::Uid>, TransportError> {
        self.0.lock().await.search(query).await
    }

    async fn store_flags(
        &mut self,
        uids: &[crate::mail::Uid],
        flags: FlagOp,
    ) -> std::result::Result<(), TransportError> {
        self.0.lock().await.store_flags(uids, flags).await
    }

    async fn move_messages(
        &mut self,
        uids: &[crate::mail::Uid],
        dest: &str,
    ) -> std::result::Result<(), TransportError> {
        self.0.lock().await.move_messages(uids, dest).await
    }

    async fn copy_messages(
        &mut self,
        uids: &[crate::mail::Uid],
        dest: &str,
    ) -> std::result::Result<(), TransportError> {
        self.0.lock().await.copy_messages(uids, dest).await
    }

    async fn delete_messages(
        &mut self,
        uids: &[crate::mail::Uid],
    ) -> std::result::Result<(), TransportError> {
        self.0.lock().await.delete_messages(uids).await
    }

    async fn append(
        &mut self,
        folder: &str,
        message: &[u8],
        flags: crate::mail::Flags,
    ) -> std::result::Result<(), TransportError> {
        self.0.lock().await.append(folder, message, flags).await
    }
}

/// Scripted transport factory. Tests register one [`FakeTransport`] per account
/// and optionally mark accounts whose connection attempt should fail. The
/// factory returns handles to the same instances, so recorded calls remain
/// visible after sync.
#[derive(Debug, Default)]
pub struct FakeTransportFactory {
    transports: Mutex<HashMap<AccountId, Arc<tokio::sync::Mutex<FakeTransport>>>>,
    imap_failures: Mutex<HashSet<AccountId>>,
    smtp_failures: Mutex<HashSet<AccountId>>,
    smtp_sent: Arc<Mutex<Vec<Vec<u8>>>>,
    smtp_send_started: Mutex<Option<Arc<Semaphore>>>,
    smtp_send_pause: Mutex<Option<Arc<Semaphore>>>,
    /// How many IMAP connections have been handed out per account. A provider
    /// session must not open more than it needs, so tests assert a ceiling here
    /// rather than counting the (shared) handle.
    imap_opens: Mutex<HashMap<AccountId, usize>>,
}

impl FakeTransportFactory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_transport(&self, id: AccountId, transport: FakeTransport) {
        self.transports
            .lock()
            .unwrap()
            .insert(id, Arc::new(tokio::sync::Mutex::new(transport)));
    }

    pub fn fail_imap(&self, id: AccountId) {
        self.imap_failures.lock().unwrap().insert(id);
    }

    /// Remove a previously scripted IMAP connection failure.
    pub fn succeed_imap(&self, id: &AccountId) {
        self.imap_failures.lock().unwrap().remove(id);
    }

    /// Pause every SMTP send after it starts. `started` receives a permit when
    /// the send begins; the send then waits for a permit on `pause`. This lets
    /// ordering tests hold a submission in flight without sleeping.
    pub fn pause_smtp_send(&self, started: Arc<Semaphore>, pause: Arc<Semaphore>) {
        *self.smtp_send_started.lock().unwrap() = Some(started);
        *self.smtp_send_pause.lock().unwrap() = Some(pause);
    }

    pub fn fail_smtp(&self, id: AccountId) {
        self.smtp_failures.lock().unwrap().insert(id);
    }

    /// Remove a previously scripted SMTP connection failure.
    pub fn succeed_smtp(&self, id: &AccountId) {
        self.smtp_failures.lock().unwrap().remove(id);
    }

    /// Raw messages accepted by the fake SMTP transport, oldest first.
    pub fn sent_raw(&self) -> Vec<Vec<u8>> {
        self.smtp_sent.lock().unwrap().clone()
    }

    pub fn clear_sent(&self) {
        self.smtp_sent.lock().unwrap().clear();
    }

    /// How many IMAP connections have been opened for `id` since the factory
    /// was created. Used to bound connection amplification.
    pub fn imap_open_count(&self, id: &AccountId) -> usize {
        self.imap_opens
            .lock()
            .unwrap()
            .get(id)
            .copied()
            .unwrap_or(0)
    }

    /// Snapshot of the scripted transport currently registered for `id`,
    /// including any calls recorded so far.
    pub async fn transport(&self, id: &AccountId) -> Option<FakeTransport> {
        let shared = { self.transports.lock().unwrap().get(id).map(Arc::clone) }?;
        Some(shared.lock().await.clone())
    }
}

/// In-memory Downloads folder for tests.
#[derive(Debug)]
pub struct FakeBackupStore {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    available: bool,
}

impl FakeBackupStore {
    pub fn new() -> Self {
        Self {
            files: Mutex::new(BTreeMap::new()),
            available: true,
        }
    }

    /// A host with no Downloads folder, so Backup and Restore are unavailable.
    pub fn without_downloads() -> Self {
        Self {
            files: Mutex::new(BTreeMap::new()),
            available: false,
        }
    }
}

impl Default for FakeBackupStore {
    fn default() -> Self {
        Self::new()
    }
}

impl BackupStore for FakeBackupStore {
    fn write(&self, name: &str, bytes: &[u8]) -> Result<()> {
        if !self.available {
            return Err("there is no Downloads folder to save a backup in".to_string());
        }
        if !crate::platform::backup::is_backup_name(name) {
            return Err(format!("{name:?} is not a backup file name"));
        }
        self.files
            .lock()
            .unwrap()
            .insert(name.to_string(), bytes.to_vec());
        Ok(())
    }

    fn list(&self) -> Result<Vec<String>> {
        if !self.available {
            return Err("there is no Downloads folder to list backups from".to_string());
        }
        let names: Vec<String> = self.files.lock().unwrap().keys().cloned().collect();
        Ok(crate::platform::backup::sort_backup_names(names))
    }

    fn read(&self, name: &str) -> Result<Vec<u8>> {
        if !self.available {
            return Err("there is no Downloads folder to read a backup from".to_string());
        }
        self.files
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .ok_or_else(|| format!("no backup named {name}"))
    }

    fn available(&self) -> bool {
        self.available
    }
}

impl TransportFactory for FakeTransportFactory {
    fn imap<'a>(&'a self, account: &'a Account) -> BoxFuture<'a, Result<Box<dyn MailTransport>>> {
        let id = account.id.clone();
        Box::pin(async move {
            if self.imap_failures.lock().unwrap().contains(&id) {
                return Err(format!("imap connection failed for {}", account.label));
            }

            let transport = { self.transports.lock().unwrap().get(&id).map(Arc::clone) };
            transport
                .map(|transport| {
                    *self
                        .imap_opens
                        .lock()
                        .unwrap()
                        .entry(id.clone())
                        .or_insert(0) += 1;
                    Box::new(FakeTransportHandle(transport)) as Box<dyn MailTransport>
                })
                .ok_or_else(|| format!("no fake IMAP transport for {}", account.label))
        })
    }

    fn smtp<'a>(&'a self, account: &'a Account) -> BoxFuture<'a, Result<Box<dyn SmtpSender>>> {
        Box::pin(async move {
            if self.smtp_failures.lock().unwrap().contains(&account.id) {
                return Err(format!("smtp connection failed for {}", account.label));
            }
            Ok(Box::new(FakeSmtp {
                sent: self.smtp_sent.clone(),
                started: self.smtp_send_started.lock().unwrap().clone(),
                pause: self.smtp_send_pause.lock().unwrap().clone(),
            }) as Box<dyn SmtpSender>)
        })
    }
}

#[cfg(test)]
mod backup_tests {
    use super::*;
    use crate::platform::BackupStore;

    #[test]
    fn fake_backup_round_trips_and_sorts_newest_first() {
        let store = FakeBackupStore::new();
        store
            .write("pige-backup-2026-10-20-090000.json", b"a")
            .unwrap();
        store
            .write("pige-backup-2026-10-21-140530.json", b"b")
            .unwrap();
        assert!(store.available());
        assert_eq!(
            store.list().unwrap(),
            vec![
                "pige-backup-2026-10-21-140530.json".to_string(),
                "pige-backup-2026-10-20-090000.json".to_string(),
            ]
        );
        assert_eq!(
            store.read("pige-backup-2026-10-20-090000.json").unwrap(),
            b"a"
        );
    }

    #[test]
    fn a_downloads_less_store_reports_unavailable() {
        let store = FakeBackupStore::without_downloads();
        assert!(!store.available());
        assert!(
            store
                .write("pige-backup-2026-10-20-090000.json", b"a")
                .is_err()
        );
    }
}

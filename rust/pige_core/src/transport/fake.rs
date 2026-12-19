//! A scripted, in-memory [`MailTransport`] for sync and mutation tests.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Semaphore;

use crate::mail::{Flags, Uid};

use super::{
    Capabilities, FlagOp, FolderState, MailTransport, MessageStructure, RemoteFolder,
    RemoteMessage, TransportError, UidRange,
};

/// Transport whose behavior is fully driven by its public fields. Messages and
/// folder state are keyed by folder name; calls are recorded so tests can
/// assert exactly what the sync engine asked for.
#[derive(Debug, Clone, Default)]
pub struct FakeTransport {
    pub folders: Vec<RemoteFolder>,
    /// Folder name -> scripted messages (any order; filtered by UID on fetch).
    pub messages: HashMap<String, Vec<RemoteMessage>>,
    /// Folder name -> state reported by `select`.
    pub states: HashMap<String, FolderState>,
    /// Folder name -> UID -> snippet text returned by `fetch_texts`.
    pub texts: HashMap<String, HashMap<Uid, String>>,
    /// Folder name -> UID -> raw body bytes returned by `fetch_body`.
    pub bodies: HashMap<String, HashMap<Uid, Vec<u8>>>,
    /// Folder name -> UID -> structure returned by `fetch_structure`. A UID
    /// without one reports no structure, so the reader fetches it whole.
    pub structures: HashMap<String, HashMap<Uid, MessageStructure>>,
    /// Folder name -> (UID, section) -> MIME entity returned by `fetch_sections`.
    pub sections: HashMap<String, HashMap<(Uid, String), Vec<u8>>>,
    /// UIDs returned by every `search` call, for Sent-copy evidence tests.
    pub search_results: Vec<Uid>,
    /// Folder name -> UIDs returned by `search` while that folder is selected.
    /// Draft replace/delete tests script the copies a Message-ID search finds
    /// in the Drafts folder without touching the Sent-copy default above.
    pub search_results_by_folder: HashMap<String, Vec<Uid>>,
    /// When true, `search` fails, modelling an unverifiable APPEND.
    pub fail_search: bool,
    pub capabilities: Capabilities,
    /// Folder names whose `select` returns an error.
    pub fail_select: HashSet<String>,
    /// Folder names whose `fetch_texts` returns an error (to simulate a retry).
    pub fail_fetch_texts: HashSet<String>,
    /// Folder names whose `append` returns an error.
    pub fail_append: HashSet<String>,

    /// After this many `fetch_learning_headers` calls, replace `messages` and
    /// `states` with [`Self::rotated_messages`] and [`Self::rotated_states`].
    /// This models an IMAP `UIDVALIDITY` reset between two history pages.
    pub rotate_after_history_fetches: Option<usize>,
    /// Replacement messages applied by the one-shot rotation above.
    pub rotated_messages: HashMap<String, Vec<RemoteMessage>>,
    /// Replacement folder states applied by the one-shot rotation above.
    pub rotated_states: HashMap<String, FolderState>,

    pub select_calls: Vec<String>,
    pub fetch_headers_calls: Vec<(String, UidRange)>,
    pub list_uids_calls: Vec<String>,
    pub fetch_learning_headers_calls: Vec<(String, Vec<Uid>)>,
    pub fetch_flags_calls: Vec<(String, Vec<Uid>)>,
    pub fetch_texts_calls: Vec<(String, Vec<Uid>, usize)>,
    pub fetch_body_calls: Vec<(String, Uid)>,
    pub fetch_sections_calls: Vec<(String, Uid, Vec<String>)>,
    pub search_calls: Vec<(String, String)>,
    pub append_calls: Vec<(String, Vec<u8>, Flags)>,
    /// Mutation call recordings: (selected folder, uids, ...).
    pub store_flags_calls: Vec<(String, Vec<Uid>, FlagOp)>,
    pub move_calls: Vec<(String, Vec<Uid>, String)>,
    pub copy_calls: Vec<(String, Vec<Uid>, String)>,
    pub delete_calls: Vec<(String, Vec<Uid>)>,
    /// When true, every mutation (`store_flags`, `move_messages`,
    /// `copy_messages`, `delete_messages`) fails, to exercise rollback.
    pub fail_mutation: bool,
    /// When true, `delete_messages` fails while other mutations succeed, to
    /// exercise the partially-applied COPY + delete fallback.
    pub fail_delete: bool,

    /// Test hooks for deterministic backfill race tests: `started` receives a
    /// permit when a header fetch begins, and the fetch waits for a permit on
    /// `pause` before returning.
    pub fetch_headers_started: Option<Arc<Semaphore>>,
    pub fetch_headers_pause: Option<Arc<Semaphore>>,
    /// Signal and optionally pause an in-flight body fetch.
    pub fetch_body_started: Option<Arc<Semaphore>>,
    pub fetch_body_pause: Option<Arc<Semaphore>>,
    /// Control connection/capability timing in mutation ordering tests.
    pub capabilities_started: Option<Arc<Semaphore>>,
    pub capabilities_pause: Option<Arc<Semaphore>>,

    /// Internal: the folder most recently selected, if any.
    pub current: Option<String>,
    /// Internal: number of completed history header fetches.
    pub history_fetches: usize,
}

impl FakeTransport {
    /// Reset call recording without touching the scripted folders/messages.
    pub fn clear_calls(&mut self) {
        self.select_calls.clear();
        self.fetch_headers_calls.clear();
        self.list_uids_calls.clear();
        self.fetch_learning_headers_calls.clear();
        self.fetch_flags_calls.clear();
        self.fetch_texts_calls.clear();
        self.fetch_body_calls.clear();
        self.fetch_sections_calls.clear();
        self.search_calls.clear();
        self.append_calls.clear();
        self.store_flags_calls.clear();
        self.move_calls.clear();
        self.copy_calls.clear();
        self.delete_calls.clear();
    }

    fn current_folder(&self) -> Result<String, TransportError> {
        self.current
            .clone()
            .ok_or_else(|| TransportError("no folder selected".to_string()))
    }
}

#[async_trait]
impl MailTransport for FakeTransport {
    async fn capabilities(&mut self) -> Result<Capabilities, TransportError> {
        if let Some(started) = &self.capabilities_started {
            started.add_permits(1);
        }
        if let Some(pause) = &self.capabilities_pause {
            let _ = pause.acquire().await;
        }
        Ok(self.capabilities)
    }

    async fn list_folders(&mut self) -> Result<Vec<RemoteFolder>, TransportError> {
        Ok(self.folders.clone())
    }

    async fn select(&mut self, folder: &RemoteFolder) -> Result<FolderState, TransportError> {
        self.select_calls.push(folder.name.clone());
        if self.fail_select.contains(&folder.name) {
            return Err(TransportError(format!("select failed for {}", folder.name)));
        }
        self.current = Some(folder.name.clone());
        Ok(self
            .states
            .get(&folder.name)
            .copied()
            .unwrap_or(FolderState {
                uidvalidity: 1,
                uidnext: 1,
                exists: 0,
                highest_modseq: None,
            }))
    }

    async fn fetch_headers(
        &mut self,
        range: UidRange,
    ) -> Result<Vec<RemoteMessage>, TransportError> {
        let folder = self.current_folder()?;
        self.fetch_headers_calls.push((folder.clone(), range));
        if let Some(started) = &self.fetch_headers_started {
            started.add_permits(1);
        }
        if let Some(pause) = &self.fetch_headers_pause {
            let _ = pause.acquire().await;
        }
        Ok(self
            .messages
            .get(&folder)
            .map(|messages| {
                messages
                    .iter()
                    .filter(|m| m.uid >= range.from && m.uid <= range.to)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn list_uids(&mut self) -> Result<Vec<Uid>, TransportError> {
        let folder = self.current_folder()?;
        self.list_uids_calls.push(folder.clone());
        // The scripted messages' UIDs are the authoritative sparse set.
        let mut uids: Vec<Uid> = self
            .messages
            .get(&folder)
            .map(|messages| messages.iter().map(|message| message.uid).collect())
            .unwrap_or_default();
        uids.sort_unstable();
        Ok(uids)
    }

    async fn fetch_learning_headers(
        &mut self,
        uids: &[Uid],
    ) -> Result<Vec<RemoteMessage>, TransportError> {
        let folder = self.current_folder()?;
        self.fetch_learning_headers_calls
            .push((folder.clone(), uids.to_vec()));
        // Fetch exactly the requested (possibly sparse) UIDs, in the order asked.
        let fetched = uids
            .iter()
            .filter_map(|uid| {
                self.messages
                    .get(&folder)
                    .and_then(|messages| messages.iter().find(|message| message.uid == *uid))
                    .cloned()
            })
            .collect();

        // One-shot epoch rotation: the page above was produced under the old
        // UIDVALIDITY, and the very next `select`/`list_uids` sees the new one.
        self.history_fetches += 1;
        if self.rotate_after_history_fetches == Some(self.history_fetches) {
            self.messages
                .extend(std::mem::take(&mut self.rotated_messages));
            self.states.extend(std::mem::take(&mut self.rotated_states));
            self.rotate_after_history_fetches = None;
        }
        Ok(fetched)
    }

    async fn fetch_texts(
        &mut self,
        uids: &[Uid],
        max_bytes: usize,
    ) -> Result<Vec<(Uid, String)>, TransportError> {
        let folder = self.current_folder()?;
        self.fetch_texts_calls
            .push((folder.clone(), uids.to_vec(), max_bytes));
        if self.fail_fetch_texts.contains(&folder) {
            return Err(TransportError(format!("fetch_texts failed for {folder}")));
        }
        let texts = self.texts.get(&folder);
        Ok(uids
            .iter()
            .map(|uid| {
                let text = texts
                    .and_then(|map| map.get(uid))
                    .cloned()
                    .unwrap_or_default();
                (*uid, truncate(&text, max_bytes))
            })
            .collect())
    }

    async fn fetch_structure(
        &mut self,
        uid: Uid,
    ) -> Result<Option<MessageStructure>, TransportError> {
        let folder = self.current_folder()?;
        Ok(self
            .structures
            .get(&folder)
            .and_then(|map| map.get(&uid))
            .cloned())
    }

    async fn fetch_sections(
        &mut self,
        uid: Uid,
        sections: &[String],
    ) -> Result<Vec<(String, Vec<u8>)>, TransportError> {
        let folder = self.current_folder()?;
        self.fetch_sections_calls
            .push((folder.clone(), uid, sections.to_vec()));
        Ok(sections
            .iter()
            .filter_map(|section| {
                self.sections
                    .get(&folder)
                    .and_then(|map| map.get(&(uid, section.clone())))
                    .map(|entity| (section.clone(), entity.clone()))
            })
            .collect())
    }

    async fn fetch_body(&mut self, uid: Uid) -> Result<Vec<u8>, TransportError> {
        let folder = self.current_folder()?;
        self.fetch_body_calls.push((folder.clone(), uid));
        if let Some(started) = &self.fetch_body_started {
            started.add_permits(1);
        }
        if let Some(pause) = &self.fetch_body_pause {
            let _ = pause.acquire().await;
        }
        Ok(self
            .bodies
            .get(&folder)
            .and_then(|map| map.get(&uid))
            .cloned()
            .unwrap_or_default())
    }

    async fn fetch_flags(&mut self, uids: &[Uid]) -> Result<Vec<(Uid, Flags)>, TransportError> {
        let folder = self.current_folder()?;
        self.fetch_flags_calls.push((folder.clone(), uids.to_vec()));
        let mut flags: HashMap<Uid, Flags> = self
            .messages
            .get(&folder)
            .map(|messages| messages.iter().map(|m| (m.uid, m.flags)).collect())
            .unwrap_or_default();
        Ok(uids
            .iter()
            .filter_map(|uid| flags.remove(uid).map(|flags| (*uid, flags)))
            .collect())
    }

    async fn search(&mut self, query: &str) -> Result<Vec<Uid>, TransportError> {
        let folder = self.current.clone().unwrap_or_default();
        self.search_calls.push((folder.clone(), query.to_string()));
        if self.fail_search {
            return Err(TransportError("search failed".to_string()));
        }
        Ok(self
            .search_results_by_folder
            .get(&folder)
            .cloned()
            .unwrap_or_else(|| self.search_results.clone()))
    }

    async fn store_flags(&mut self, uids: &[Uid], flags: FlagOp) -> Result<(), TransportError> {
        let folder = self.current_folder()?;
        self.store_flags_calls.push((folder, uids.to_vec(), flags));
        if self.fail_mutation {
            return Err(TransportError("mutation failed".to_string()));
        }
        Ok(())
    }

    async fn move_messages(&mut self, uids: &[Uid], dest: &str) -> Result<(), TransportError> {
        let folder = self.current_folder()?;
        self.move_calls
            .push((folder, uids.to_vec(), dest.to_string()));
        if self.fail_mutation {
            return Err(TransportError("mutation failed".to_string()));
        }
        Ok(())
    }

    async fn copy_messages(&mut self, uids: &[Uid], dest: &str) -> Result<(), TransportError> {
        let folder = self.current_folder()?;
        self.copy_calls
            .push((folder, uids.to_vec(), dest.to_string()));
        if self.fail_mutation {
            return Err(TransportError("mutation failed".to_string()));
        }
        Ok(())
    }

    async fn delete_messages(&mut self, uids: &[Uid]) -> Result<(), TransportError> {
        let folder = self.current_folder()?;
        let deleted: Vec<Uid> = uids.to_vec();
        self.delete_calls.push((folder.clone(), deleted.clone()));
        if self.fail_mutation || self.fail_delete {
            return Err(TransportError("mutation failed".to_string()));
        }
        // Model a real server: `\Deleted` + expunge means later listings,
        // searches, and body fetches no longer see the message.
        if let Some(messages) = self.messages.get_mut(&folder) {
            messages.retain(|message| !deleted.contains(&message.uid));
        }
        if let Some(bodies) = self.bodies.get_mut(&folder) {
            for uid in deleted {
                bodies.remove(&uid);
            }
        }
        Ok(())
    }

    async fn append(
        &mut self,
        folder: &str,
        message: &[u8],
        flags: Flags,
    ) -> Result<(), TransportError> {
        self.append_calls
            .push((folder.to_string(), message.to_vec(), flags));
        if self.fail_append.contains(folder) {
            return Err(TransportError(format!("append failed for {folder}")));
        }
        // Model a real server: the appended message joins the folder under a
        // fresh UID, so later listings, searches over real contents, and body
        // fetches see it. (Searches stay scripted; append does not invent
        // matches for them.)
        let next = self
            .messages
            .get(folder)
            .map(|messages| messages.iter().map(|m| m.uid.0).max().unwrap_or(0) + 1)
            .unwrap_or(1);
        let header = crate::mail::parse::parse_header_block(message).unwrap_or_default();
        self.messages
            .entry(folder.to_string())
            .or_default()
            .push(RemoteMessage {
                uid: Uid(next),
                header,
                flags,
                size: message.len() as u32,
            });
        self.bodies
            .entry(folder.to_string())
            .or_default()
            .insert(Uid(next), message.to_vec());
        Ok(())
    }
}

/// Truncate `text` to at most `max_bytes` bytes on a UTF-8 character boundary.
fn truncate(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

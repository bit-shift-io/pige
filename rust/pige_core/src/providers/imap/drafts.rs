//! IMAP Drafts persistence behind the provider boundary.
//!
//! IMAP has no draft entity, so a draft is a message APPENDed into the
//! Drafts-role folder. The adapter's protocol details:
//!
//! - The draft's **Message-ID is its remote identity**. It is the only IMAP
//!   identity that survives a UIDVALIDITY reset, and it is what later two-way
//!   sync dedups on. Every APPEND for the same draft reuses it.
//! - **Update is replace**: append the new copy first (so the draft is never
//!   lost mid-replace), then delete the copies found before the append. A
//!   crash between the two leaves a duplicate that the next push or the
//!   Message-ID dedup removes — never a missing draft.
//! - **Delete proves before deleting**: it searches the folder by Message-ID
//!   and removes exactly what it finds. An absent draft is already a success.
//!
//! The Drafts folder is always located by its role, never by name.

use std::sync::Arc;

use async_trait::async_trait;

use crate::account::Account;
use crate::mail::{Flags, FolderKind};
use crate::platform::TransportFactory;
use crate::providers::error::ProviderError;
use crate::providers::traits::DraftService;
use crate::providers::types::{DraftIdentity, DraftPayload, OperationContext, ProviderDraft};
use crate::send::compose::raw_message_id;
use crate::transport::{MailTransport, RemoteFolder};

/// Client-managed draft copies in the account's Drafts folder.
pub struct ImapDrafts {
    transports: Arc<dyn TransportFactory>,
    account: Account,
    /// The session's IMAP connection, when built inside a session; without
    /// it each operation opens its own.
    shared: Option<super::SharedImap>,
}

impl ImapDrafts {
    pub fn new(transports: Arc<dyn TransportFactory>, account: Account) -> Self {
        Self {
            transports,
            account,
            shared: None,
        }
    }

    /// Use the session's IMAP connection instead of opening a new one.
    pub(crate) fn with_imap(mut self, shared: super::SharedImap) -> Self {
        self.shared = Some(shared);
        self
    }

    /// The session's IMAP connection, or a newly opened one.
    async fn imap_connection(&self) -> crate::platform::Result<Box<dyn MailTransport>> {
        match &self.shared {
            Some(shared) => Ok(Box::new(super::SharedTransport::new(shared.clone()))),
            None => self.transports.imap(&self.account).await,
        }
    }

    async fn open_imap(&self) -> Result<Box<dyn MailTransport>, ProviderError> {
        self.imap_connection().await.map_err(|error| {
            log::warn!("{} connect failed: {error}", module_path!());
            ProviderError::offline("the mail server is not reachable").with_source_detail(error)
        })
    }

    /// Locate the Drafts folder by role. A server without one has nowhere to
    /// store drafts; that is a capability gap, not a transient fault.
    async fn drafts_folder(
        &self,
        imap: &mut dyn MailTransport,
    ) -> Result<RemoteFolder, ProviderError> {
        let folders = imap.list_folders().await.map_err(draft_transport_error)?;
        let folder = folders
            .iter()
            .find(|folder| folder.kind == FolderKind::Drafts)
            .ok_or_else(|| ProviderError::unsupported("the account has no Drafts folder"))?;
        Ok(RemoteFolder {
            name: folder.name.clone(),
            delimiter: folder.delimiter.clone(),
            kind: folder.kind,
            selectable: true,
        })
    }

    /// Every UID currently holding `message_id` in the Drafts folder.
    async fn uids_for(
        imap: &mut dyn MailTransport,
        message_id: &str,
    ) -> Result<Vec<crate::mail::Uid>, ProviderError> {
        let query = format!("HEADER Message-ID \"{}\"", message_id.replace('"', ""));
        imap.search(&query).await.map_err(|error| {
            ProviderError::transient("the Drafts folder could not be searched")
                .with_source_detail(error.to_string())
        })
    }

    async fn select_drafts(
        imap: &mut dyn MailTransport,
        folder: &RemoteFolder,
    ) -> Result<(), ProviderError> {
        imap.select(folder)
            .await
            .map(|_| ())
            .map_err(draft_transport_error)
    }

    fn draft_flags() -> Flags {
        Flags {
            seen: true,
            draft: true,
            ..Flags::default()
        }
    }
}

#[async_trait]
impl DraftService for ImapDrafts {
    async fn create_draft(
        &mut self,
        draft: &DraftPayload,
        ctx: &OperationContext,
    ) -> Result<DraftIdentity, ProviderError> {
        ctx.ensure_active()?;
        let message_id = draft_message_id(&draft.raw)?;
        let mut imap = self.open_imap().await?;
        let folder = self.drafts_folder(&mut *imap).await?;
        Self::select_drafts(&mut *imap, &folder).await?;
        imap.append(&folder.name, &draft.raw, Self::draft_flags())
            .await
            .map_err(|error| {
                ProviderError::transient("the draft could not be stored")
                    .with_source_detail(error.to_string())
            })?;
        Ok(DraftIdentity {
            remote_id: message_id,
            folder: folder.name,
            provider_updated_at: stored_date(&draft.raw),
        })
    }

    async fn update_draft(
        &mut self,
        identity: &DraftIdentity,
        draft: &DraftPayload,
        ctx: &OperationContext,
    ) -> Result<DraftIdentity, ProviderError> {
        ctx.ensure_active()?;
        let message_id = draft_message_id(&draft.raw)?;
        let mut imap = self.open_imap().await?;
        let folder = self.drafts_folder(&mut *imap).await?;
        Self::select_drafts(&mut *imap, &folder).await?;

        // Collect the stale copies — by the *stored* identity, so a degraded
        // edit that changed the Message-ID still replaces what is there —
        // before appending, so the delete set can never include the copy
        // written below.
        let stale = Self::uids_for(&mut *imap, &identity.remote_id).await?;

        // New copy first: an interruption between these steps leaves two
        // copies of the same draft, never none.
        imap.append(&folder.name, &draft.raw, Self::draft_flags())
            .await
            .map_err(|error| {
                ProviderError::transient("the draft could not be stored")
                    .with_source_detail(error.to_string())
            })?;
        if !stale.is_empty() {
            imap.delete_messages(&stale).await.map_err(|error| {
                ProviderError::transient("the stale draft copy could not be removed")
                    .with_source_detail(error.to_string())
            })?;
        }
        Ok(DraftIdentity {
            remote_id: message_id,
            folder: folder.name,
            provider_updated_at: stored_date(&draft.raw),
        })
    }

    async fn delete_draft(
        &mut self,
        identity: &DraftIdentity,
        ctx: &OperationContext,
    ) -> Result<(), ProviderError> {
        ctx.ensure_active()?;
        let mut imap = self.open_imap().await?;
        let folder = self.drafts_folder(&mut *imap).await?;
        Self::select_drafts(&mut *imap, &folder).await?;

        // The identity is the draft's Message-ID: prove exactly which
        // messages carry it, and remove those. An empty result means the
        // copy is already gone.
        let stale = Self::uids_for(&mut *imap, &identity.remote_id).await?;
        if stale.is_empty() {
            return Ok(());
        }
        imap.delete_messages(&stale).await.map_err(|error| {
            ProviderError::transient("the draft copy could not be removed")
                .with_source_detail(error.to_string())
        })
    }

    async fn list_drafts(
        &mut self,
        ctx: &OperationContext,
    ) -> Result<Vec<ProviderDraft>, ProviderError> {
        ctx.ensure_active()?;
        let mut imap = self.open_imap().await?;
        let folder = self.drafts_folder(&mut *imap).await?;
        Self::select_drafts(&mut *imap, &folder).await?;

        let uids = imap.list_uids().await.map_err(draft_transport_error)?;
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let headers = imap
            .fetch_headers(crate::transport::UidRange {
                from: uids[0],
                to: *uids.last().expect("uids is not empty"),
            })
            .await
            .map_err(draft_transport_error)?;
        Ok(headers
            .into_iter()
            .map(|message| {
                let identity = DraftIdentity {
                    remote_id: message.header.message_id.clone().unwrap_or_default(),
                    folder: folder.name.clone(),
                    provider_updated_at: Some(message.header.date),
                };
                ProviderDraft {
                    identity,
                    message_id: message.header.message_id,
                }
            })
            .collect())
    }

    async fn fetch_draft(
        &mut self,
        identity: &DraftIdentity,
        ctx: &OperationContext,
    ) -> Result<Option<Vec<u8>>, ProviderError> {
        ctx.ensure_active()?;
        let mut imap = self.open_imap().await?;
        let folder = self.drafts_folder(&mut *imap).await?;
        Self::select_drafts(&mut *imap, &folder).await?;

        // The identity is the draft's Message-ID: prove exactly which messages
        // carry it. A replace interrupted between append and delete leaves two
        // copies, and the newest one is the stored draft.
        let mut uids = Self::uids_for(&mut *imap, &identity.remote_id).await?;
        uids.sort_unstable();
        let Some(uid) = uids.pop() else {
            // Deleted between the listing and this fetch: nothing to pull.
            return Ok(None);
        };
        let raw = imap.fetch_body(uid).await.map_err(draft_transport_error)?;
        Ok((!raw.is_empty()).then_some(raw))
    }
}

/// The draft bytes must carry the Message-ID that names their remote identity.
fn draft_message_id(raw: &[u8]) -> Result<String, ProviderError> {
    raw_message_id(raw).ok_or_else(|| {
        ProviderError::new(
            crate::providers::ErrorKind::Forbidden,
            "the draft has no Message-ID to identify it",
        )
    })
}

/// The provider timestamp a later listing reports for these bytes: the
/// message's own Date header. Deriving it at push time keeps the stored
/// identity equal to the copy a pull pass later lists, so an unchanged draft
/// never looks newer on the server.
fn stored_date(raw: &[u8]) -> Option<i64> {
    crate::mail::parse::parse_header_block(raw)
        .ok()
        .map(|header| header.date)
        .filter(|date| *date > 0)
}

fn draft_transport_error(error: crate::transport::TransportError) -> ProviderError {
    ProviderError::transient("the Drafts folder could not be read")
        .with_source_detail(error.to_string())
}

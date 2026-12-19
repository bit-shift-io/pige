//! Mail domain types shared by the store, sync engine, and API. No iced or
//! platform-specific code belongs in this module.

pub mod address;
pub mod attachment;
pub mod message;
pub mod parse;
pub mod thread;

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use address::{Address, sender_display};
pub use attachment::{
    AttachmentDisposition, AttachmentError, AttachmentPart, MAX_ATTACHMENT_BYTES, attachment_bytes,
    cache_attachment, check_attachment_size, entity_bytes, extract_attachments,
    safe_attachment_filename,
};
pub use message::{Conversation, Flags, MessageHeader, StoredMessage};
pub use parse::{
    ParseError, body_parts, decode_rfc2047, normalized_subject, parse_flags, parse_header_block,
    snippet_from_message, snippet_from_parts,
};
pub use thread::ThreadAssigner;

/// Typed wrapper so folder, message, and thread ids cannot be mixed up.
macro_rules! id_type {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub struct $name(pub String);

        impl $name {
            pub fn new() -> Self {
                Self(Uuid::new_v4().to_string())
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

id_type!(
    FolderId,
    "Stable local identifier for a folder within one account."
);
id_type!(MessageId, "Stable local identifier for one cached message.");
id_type!(
    ThreadId,
    "Conversation identifier shared by every message in a conversation."
);

/// IMAP UID, scoped to a folder and UIDVALIDITY epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Uid(pub u32);

impl From<u32> for Uid {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

impl fmt::Display for Uid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FolderKind {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Archive,
    Junk,
    Other,
}

impl FolderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Sent => "sent",
            Self::Drafts => "drafts",
            Self::Trash => "trash",
            Self::Archive => "archive",
            Self::Junk => "junk",
            Self::Other => "other",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "inbox" => Some(Self::Inbox),
            "sent" => Some(Self::Sent),
            "drafts" => Some(Self::Drafts),
            "trash" => Some(Self::Trash),
            "archive" => Some(Self::Archive),
            "junk" => Some(Self::Junk),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}

/// Gmail's top-level `[Gmail]` / `[Google Mail]` container: a `\NoSelect`
/// parent for All Mail, Bin, Drafts and the rest that holds no mail itself, so
/// navigation hides it.
pub fn is_hidden_container(name: &str) -> bool {
    ["[Gmail]", "[Google Mail]"]
        .iter()
        .any(|container| name.eq_ignore_ascii_case(container))
}

/// Sort key for a folder in navigation, following Gmail's default order:
/// Inbox, Starred, Important, Sent, Drafts, All Mail (archive), Spam, Bin,
/// then every other folder or label alphabetically by its display name. On
/// other servers the same rule gives Inbox, Sent, Drafts, Archive, Junk,
/// Trash, then the rest A–Z.
pub fn folder_order(name: &str, delimiter: Option<&str>, kind: FolderKind) -> (u8, String) {
    let display = folder_display_name(name, delimiter);
    let in_gmail_container = ["[Gmail]", "[Google Mail]"].iter().any(|container| {
        name.len() > container.len() && name[..container.len()].eq_ignore_ascii_case(container)
    });
    let rank = match kind {
        FolderKind::Inbox => 0,
        FolderKind::Sent => 3,
        FolderKind::Drafts => 4,
        FolderKind::Archive => 5,
        FolderKind::Junk => 6,
        FolderKind::Trash => 7,
        FolderKind::Other if in_gmail_container && display.eq_ignore_ascii_case("Starred") => 1,
        FolderKind::Other if in_gmail_container && display.eq_ignore_ascii_case("Important") => 2,
        FolderKind::Other => 8,
    };
    (rank, display.to_lowercase())
}

/// The name to show for a server folder. The server name stays the folder's
/// identity; this only tidies presentation:
/// - Gmail's `[Gmail]/` (or `[Google Mail]/`) container prefix is dropped, so
///   `[Gmail]/Sent Mail` shows as `Sent Mail`.
/// - `INBOX` shows as `Inbox`, and a folder nested under it (Dovecot/Courier
///   style `INBOX.Work`) shows without the `INBOX` prefix.
pub fn folder_display_name(name: &str, delimiter: Option<&str>) -> String {
    let delimiters: Vec<&str> = match delimiter {
        Some(delimiter) if !delimiter.is_empty() => vec![delimiter],
        _ => vec!["/", "."],
    };
    for container in ["[Gmail]", "[Google Mail]"] {
        for delimiter in &delimiters {
            let prefix = format!("{container}{delimiter}");
            if let Some(rest) = name.strip_prefix(&prefix)
                && !rest.is_empty()
            {
                return rest.to_string();
            }
        }
    }
    if name.eq_ignore_ascii_case("INBOX") {
        return "Inbox".to_string();
    }
    for delimiter in &delimiters {
        if name.len() > 5 + delimiter.len()
            && name[..5].eq_ignore_ascii_case("INBOX")
            && name[5..].starts_with(delimiter)
        {
            return name[5 + delimiter.len()..].to_string();
        }
    }
    name.to_string()
}

/// Remote folder plus its cached sync state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub id: FolderId,
    pub account_id: crate::account::AccountId,
    pub name: String,
    /// Hierarchy delimiter reported by the server, if any.
    pub delimiter: Option<String>,
    pub kind: FolderKind,
    pub unread: u32,
    pub total: u32,
    pub uidvalidity: Option<u32>,
    pub uidnext: Option<u32>,
}

/// How long an opened folder stays above its account's folded "More" group.
pub const RECENT_FOLDER_SECS: i64 = 7 * 24 * 60 * 60;

/// Which of an account's folders navigation shows above its folded "More"
/// group: Inbox always, plus every folder opened in the last
/// [`RECENT_FOLDER_SECS`] (a week) before `now`. When folding would hide at
/// most one folder, everything is shown.
pub fn recent_folders(
    folders: &[(FolderId, FolderKind)],
    last_opened: &std::collections::HashMap<FolderId, i64>,
    now: i64,
) -> std::collections::HashSet<FolderId> {
    let shown: std::collections::HashSet<FolderId> = folders
        .iter()
        .filter(|(id, kind)| {
            *kind == FolderKind::Inbox
                || last_opened
                    .get(id)
                    .is_some_and(|at| now - at <= RECENT_FOLDER_SECS)
        })
        .map(|(id, _)| id.clone())
        .collect();
    if folders.len().saturating_sub(shown.len()) <= 1 {
        return folders.iter().map(|(id, _)| id.clone()).collect();
    }
    shown
}

#[cfg(test)]
mod folder_name_tests {
    use super::{
        FolderId, FolderKind, folder_display_name, folder_order, is_hidden_container,
        recent_folders,
    };
    use std::collections::HashMap;

    fn ids(names: &[&str]) -> std::collections::HashSet<FolderId> {
        names
            .iter()
            .map(|name| FolderId(name.to_string()))
            .collect()
    }

    #[test]
    fn recent_folders_are_inbox_and_those_opened_this_week() {
        const DAY: i64 = 24 * 60 * 60;
        let now = 100 * DAY;
        let folders: Vec<(FolderId, FolderKind)> = [
            ("inbox", FolderKind::Inbox),
            ("sent", FolderKind::Sent),
            ("drafts", FolderKind::Drafts),
            ("spam", FolderKind::Junk),
            ("store", FolderKind::Other),
            ("receipts", FolderKind::Other),
        ]
        .iter()
        .map(|(id, kind)| (FolderId(id.to_string()), *kind))
        .collect();
        let opened = |list: &[(&str, i64)]| -> HashMap<FolderId, i64> {
            list.iter()
                .map(|(id, at)| (FolderId(id.to_string()), *at))
                .collect()
        };

        // Nothing opened: just Inbox.
        assert_eq!(
            recent_folders(&folders, &HashMap::new(), now),
            ids(&["inbox"])
        );
        // Opened within the week stays; opened eight days ago drops off.
        assert_eq!(
            recent_folders(
                &folders,
                &opened(&[
                    ("store", now - DAY),
                    ("sent", now - 7 * DAY),
                    ("receipts", now - 8 * DAY)
                ]),
                now,
            ),
            ids(&["inbox", "store", "sent"])
        );
        // Folding that would hide a single folder shows everything instead.
        assert_eq!(recent_folders(&folders[..2], &HashMap::new(), now).len(), 2);
    }

    #[test]
    fn gmail_folders_sort_like_gmail_and_hide_the_container() {
        let folders = [
            ("[Gmail]/Bin", FolderKind::Trash),
            ("Store", FolderKind::Other),
            ("[Gmail]/Spam", FolderKind::Junk),
            ("[Gmail]/All Mail", FolderKind::Archive),
            ("[Gmail]/Drafts", FolderKind::Drafts),
            ("[Gmail]/Sent Mail", FolderKind::Sent),
            ("[Gmail]/Important", FolderKind::Other),
            ("Apple", FolderKind::Other),
            ("[Gmail]/Starred", FolderKind::Other),
            ("INBOX", FolderKind::Inbox),
        ];
        let mut sorted: Vec<_> = folders
            .iter()
            .map(|(name, kind)| (folder_order(name, Some("/"), *kind), *name))
            .collect();
        sorted.sort();
        let names: Vec<&str> = sorted.into_iter().map(|(_, name)| name).collect();
        assert_eq!(
            names,
            [
                "INBOX",
                "[Gmail]/Starred",
                "[Gmail]/Important",
                "[Gmail]/Sent Mail",
                "[Gmail]/Drafts",
                "[Gmail]/All Mail",
                "[Gmail]/Spam",
                "[Gmail]/Bin",
                "Apple",
                "Store",
            ]
        );
        assert!(is_hidden_container("[Gmail]"));
        assert!(is_hidden_container("[Google Mail]"));
        assert!(!is_hidden_container("[Gmail]/Starred"));
        // A user's own "Important" folder is just a folder.
        assert_eq!(folder_order("Important", Some("/"), FolderKind::Other).0, 8);
    }

    #[test]
    fn gmail_container_prefix_is_hidden() {
        assert_eq!(
            folder_display_name("[Gmail]/Sent Mail", Some("/")),
            "Sent Mail"
        );
        assert_eq!(folder_display_name("[Gmail]/All Mail", None), "All Mail");
        assert_eq!(folder_display_name("[Google Mail]/Bin", Some("/")), "Bin");
        assert_eq!(folder_display_name("[Gmail]", Some("/")), "[Gmail]");
    }

    #[test]
    fn inbox_and_inbox_children_are_tidied() {
        assert_eq!(folder_display_name("INBOX", Some("/")), "Inbox");
        assert_eq!(folder_display_name("INBOX.Work", Some(".")), "Work");
        assert_eq!(folder_display_name("INBOXES", Some(".")), "INBOXES");
        assert_eq!(
            folder_display_name("Receipts/2026", Some("/")),
            "Receipts/2026"
        );
    }
}

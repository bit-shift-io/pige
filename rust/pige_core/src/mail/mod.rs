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

#[cfg(test)]
mod folder_name_tests {
    use super::folder_display_name;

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

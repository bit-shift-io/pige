//! The single modal surface drawn over the shell.
//!
//! Menus, pickers and confirmations are mutually exclusive: opening one
//! replaces whatever was open. Holding them as one enum makes "two dialogs at
//! once" unrepresentable and gives Back one place to close the topmost.

use crate::app::{App, AttachmentPreview, LearningConfirm};

/// What is currently drawn over the shell, if anything.
#[derive(Debug)]
pub enum Overlay {
    /// The reader app bar's overflow menu.
    ReaderMenu,
    /// The reader's "Move to folder" picker.
    MovePicker,
    /// The reader's permanent-delete confirmation.
    DeleteConfirm,
    /// A picture previewed from a received attachment.
    AttachmentPreview(AttachmentPreview),
    /// Candidate backup names in the Advanced restore picker.
    RestorePicker(Vec<String>),
    /// The backup name awaiting a restore confirmation.
    RestoreConfirm(String),
    /// The Advanced factory-reset confirmation.
    ResetConfirm,
    /// A pending clear/rebuild of one account's learned recipients.
    LearningConfirm(LearningConfirm),
}

/// The kind of an [`Overlay`], for closing "this overlay if it is open"
/// without naming its payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayKind {
    ReaderMenu,
    MovePicker,
    DeleteConfirm,
    AttachmentPreview,
    RestorePicker,
    RestoreConfirm,
    ResetConfirm,
    LearningConfirm,
}

impl Overlay {
    pub fn kind(&self) -> OverlayKind {
        match self {
            Self::ReaderMenu => OverlayKind::ReaderMenu,
            Self::MovePicker => OverlayKind::MovePicker,
            Self::DeleteConfirm => OverlayKind::DeleteConfirm,
            Self::AttachmentPreview(_) => OverlayKind::AttachmentPreview,
            Self::RestorePicker(_) => OverlayKind::RestorePicker,
            Self::RestoreConfirm(_) => OverlayKind::RestoreConfirm,
            Self::ResetConfirm => OverlayKind::ResetConfirm,
            Self::LearningConfirm(_) => OverlayKind::LearningConfirm,
        }
    }
}

impl App {
    /// Show `overlay`, replacing any other.
    pub(crate) fn open_overlay(&mut self, overlay: Overlay) {
        self.overlay = Some(overlay);
    }

    /// Close the overlay only if it is of `kind`.
    pub(crate) fn dismiss(&mut self, kind: OverlayKind) {
        if self.overlay.as_ref().is_some_and(|o| o.kind() == kind) {
            self.overlay = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn is_open(&self, kind: OverlayKind) -> bool {
        self.overlay.as_ref().is_some_and(|o| o.kind() == kind)
    }

    #[cfg(test)]
    pub(crate) fn attachment_preview(&self) -> Option<&AttachmentPreview> {
        match &self.overlay {
            Some(Overlay::AttachmentPreview(preview)) => Some(preview),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn restore_picker(&self) -> Option<&Vec<String>> {
        match &self.overlay {
            Some(Overlay::RestorePicker(names)) => Some(names),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn restore_confirm(&self) -> Option<&str> {
        match &self.overlay {
            Some(Overlay::RestoreConfirm(name)) => Some(name),
            _ => None,
        }
    }

    /// Take the pending restore name, closing the confirmation.
    pub(crate) fn take_restore_confirm(&mut self) -> Option<String> {
        match self.overlay.take() {
            Some(Overlay::RestoreConfirm(name)) => Some(name),
            other => {
                self.overlay = other;
                None
            }
        }
    }

    /// Take the pending learning action, closing the confirmation.
    pub(crate) fn take_learning_confirm(&mut self) -> Option<LearningConfirm> {
        match self.overlay.take() {
            Some(Overlay::LearningConfirm(confirm)) => Some(confirm),
            other => {
                self.overlay = other;
                None
            }
        }
    }
}

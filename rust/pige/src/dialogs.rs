//! Native and platform file dialogs, as iced Tasks whose results arrive as
//! messages and never block `view()`. Desktop uses rfd; Android hands the
//! request to the SAF bridge. Callers see one signature per dialog; the
//! platform split lives here.

use iced::Task;
use pige_core::mail::MessageId;

use crate::message::Message;

/// Native save dialogs (rfd). The dialogs run as iced Tasks so their results
/// arrive as messages and never block `view()`. Android replaces this branch
/// with the SAF equivalents in a later slice.
#[cfg(not(target_os = "android"))]
pub(crate) fn save_attachment_dialog(
    message: MessageId,
    part: String,
    filename: String,
    _content_type: String,
) -> Task<Message> {
    Task::perform(
        async move {
            rfd::AsyncFileDialog::new()
                .set_file_name(&filename)
                .save_file()
                .await
                .map(|file| file.path().to_path_buf())
        },
        move |destination| Message::SaveAttachmentChosen {
            message: message.clone(),
            part: part.clone(),
            destination,
        },
    )
}

/// The file picker for attaching to a message. Several files can be chosen at
/// once; a cancelled dialog changes nothing.
#[cfg(not(target_os = "android"))]
pub(crate) fn attach_files_dialog() -> Task<Message> {
    Task::perform(
        async move {
            rfd::AsyncFileDialog::new()
                .set_title("Attach files")
                .pick_files()
                .await
                .map(|files| {
                    files
                        .into_iter()
                        .map(|file| file.path().to_path_buf())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        },
        Message::ComposeFilesPicked,
    )
}

/// Android has no document picker for attaching yet: the SAF bridge only
/// creates and writes documents today.
#[cfg(target_os = "android")]
pub(crate) fn attach_files_dialog() -> Task<Message> {
    Task::done(Message::Error(
        "Attaching files is not available on Android yet.".to_string(),
    ))
}

/// The Save all folder picker. The chosen folder receives one file per
/// attachment, overwriting existing files.
#[cfg(not(target_os = "android"))]
pub(crate) fn save_all_folder_dialog(message: MessageId) -> Task<Message> {
    Task::perform(
        async move {
            rfd::AsyncFileDialog::new()
                .pick_folder()
                .await
                .map(|folder| folder.path().to_path_buf())
        },
        move |directory| Message::SaveAllFolderChosen {
            message: message.clone(),
            directory,
        },
    )
}

/// Android hands the save request to the SAF bridge. The picked target comes
/// back as a core event; the bytes are then delivered in one bridge call.
#[cfg(target_os = "android")]
pub(crate) fn save_attachment_dialog(
    message: MessageId,
    part: String,
    filename: String,
    content_type: String,
) -> Task<Message> {
    match crate::platform::attachment_picker() {
        Some(picker) => open_attachment_save_dialog(picker, message, part, filename, content_type),
        None => Task::done(Message::Error(
            "Saving attachments is unavailable.".to_string(),
        )),
    }
}

/// Android opens the SAF document-tree picker for Save all.
#[cfg(target_os = "android")]
pub(crate) fn save_all_folder_dialog(message: MessageId) -> Task<Message> {
    match crate::platform::attachment_picker() {
        Some(picker) => open_save_all_tree_dialog(picker, message),
        None => Task::done(Message::Error("Save all is unavailable.".to_string())),
    }
}

/// Launch the SAF create-document picker for one attachment and remember the
/// request, so the picked target can be paired with this part. The result
/// arrives as a core event mapped to [`Message::AttachmentDestinationPicked`].
/// Host builds never call this (their dialogs are rfd Tasks), but the dispatch
/// tests do; hence the dead-code allowance there.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn open_attachment_save_dialog(
    picker: std::sync::Arc<dyn pige_core::platform::DocumentPicker>,
    message: MessageId,
    part: String,
    filename: String,
    content_type: String,
) -> Task<Message> {
    let request = crate::platform::next_save_request();
    if let Err(error) = picker.request_create_document(&request, &filename, &content_type) {
        return Task::done(Message::Error(format!("open save dialog: {error}")));
    }
    crate::platform::record_pending_save(
        request,
        crate::platform::PendingSave::Single {
            message,
            part,
            filename,
            content_type,
        },
    );
    Task::none()
}

/// Launch the SAF tree picker for Save all and remember the request. Host
/// builds never call this; the dispatch tests do.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn open_save_all_tree_dialog(
    picker: std::sync::Arc<dyn pige_core::platform::DocumentPicker>,
    message: MessageId,
) -> Task<Message> {
    let request = crate::platform::next_save_request();
    if let Err(error) = picker.request_open_tree(&request) {
        return Task::done(Message::Error(format!("open Save all picker: {error}")));
    }
    crate::platform::record_pending_save(request, crate::platform::PendingSave::All { message });
    Task::none()
}

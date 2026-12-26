//! Receiving-side attachment actions: open, preview and save.

use super::*;

impl App {
    pub(super) fn update_attachments(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::OpenAttachment(message, part) => {
                return Task::perform(
                    async move { api::open_attachment(&message, &part).await },
                    |result| match result {
                        Ok(_) => Message::Noop,
                        Err(error) => Message::Error(error),
                    },
                );
            }
            Message::PreviewAttachment {
                message,
                part,
                filename,
            } => {
                return Task::perform(
                    async move {
                        let path = api::attachment_file(&message, &part).await?;
                        Ok(crate::app::AttachmentPreview {
                            message,
                            part,
                            filename,
                            handle: iced::widget::image::Handle::from_path(path),
                        })
                    },
                    Message::AttachmentPreviewReady,
                );
            }
            Message::AttachmentPreviewReady(result) => match result {
                Ok(preview) => self.open_overlay(Overlay::AttachmentPreview(preview)),
                Err(error) => return self.show_toast(error),
            },
            Message::CloseAttachmentPreview => self.dismiss(OverlayKind::AttachmentPreview),
            Message::SaveAttachmentAs {
                message,
                part,
                filename,
                content_type,
            } => return save_attachment_dialog(message, part, filename, content_type),
            Message::SaveAttachmentChosen {
                message,
                part,
                destination,
            } => {
                if let Some(destination) = destination {
                    return Task::perform(
                        async move { api::save_attachment_to(&message, &part, &destination).await },
                        Message::AttachmentSaved,
                    );
                }
            }
            Message::AttachmentSaved(result) => match result {
                Ok(path) => {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.to_string_lossy().into_owned());
                    return self.show_toast(format!("Saved {name}."));
                }
                Err(error) => return self.show_toast(error),
            },
            Message::SaveAllAttachments(message) => return save_all_folder_dialog(message),
            Message::SaveAllFolderChosen { message, directory } => {
                if let Some(directory) = directory {
                    let Some(parts) = message_attachments(&self.snapshot, &message) else {
                        return Task::none();
                    };
                    return Task::perform(
                        async move { api::save_attachments_to(&message, &parts, &directory).await },
                        Message::AttachmentsSaved,
                    );
                }
            }
            Message::AttachmentsSaved(result) => match result {
                Ok(paths) => {
                    let count = paths.len();
                    return self.show_toast(format!(
                        "Saved {count} {}.",
                        if count == 1 { "file" } else { "files" }
                    ));
                }
                Err(error) => return self.show_toast(error),
            },
            Message::AttachmentDestinationPicked { request, uri } => {
                // Save all names its message when the picker opens, so a thread
                // with several attachment-carrying messages saves the right one.
                let open =
                    crate::platform::pending_save_all_message(&request).and_then(|message| {
                        message_attachments(&self.snapshot, &message).map(|parts| (message, parts))
                    });
                return attachment_save_picked(
                    crate::platform::attachment_picker(),
                    request,
                    uri,
                    open,
                );
            }
            Message::AttachmentSavedToUri(result) => match result {
                Ok(name) => return self.show_toast(format!("Saved {name}.")),
                Err(error) => return self.show_toast(error),
            },
            Message::AttachmentsSavedToTree(result) => match result {
                Ok(count) => {
                    return self.show_toast(format!(
                        "Saved {count} {}.",
                        if count == 1 { "file" } else { "files" }
                    ));
                }
                Err(error) => return self.show_toast(error),
            },
            #[allow(unreachable_patterns)]
            other => unreachable!("attachments: unrouted message {other:?}"),
        }

        Task::none()
    }
}

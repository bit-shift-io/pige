//! The reader pane: subject, sender summary, message body, and an expandable
//! "Earlier messages" section. Remote images stay as blocked placeholders; v1
//! never fetches remote bytes, so there is no "Load images" action.

use iced::widget::{column, container, row, space, stack};
use iced::{Alignment, Element, Fill, Length};
use pige_core::account::AccountId;
use pige_core::api::{self, ConversationDetail, MessageBody, MessageSummary};

/// A normalized provider signature verdict rendered beside the message header.
/// `NotApplicable` (ordinary IMAP mail) renders nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignatureBadge {
    pub status: SignatureStatus,
}

impl SignatureBadge {
    pub fn label(self) -> &'static str {
        match self.status {
            SignatureStatus::Verified => "Signature verified",
            SignatureStatus::Unsigned => "No signature",
            SignatureStatus::Unverified => "Signature unverified",
            SignatureStatus::Invalid => "Signature invalid",
            SignatureStatus::Unsupported => "Signature unsupported",
            SignatureStatus::NotApplicable => "",
        }
    }

    /// A failed or unsupported signature is a warning at reader level; a
    /// decrypted body is never silently presented as verified.
    pub fn is_error(self) -> bool {
        matches!(
            self.status,
            SignatureStatus::Invalid | SignatureStatus::Unsupported
        )
    }

    pub fn is_positive(self) -> bool {
        self.status == SignatureStatus::Verified
    }
}

pub fn signature_badge(status: SignatureStatus) -> Option<SignatureBadge> {
    (status != SignatureStatus::NotApplicable).then_some(SignatureBadge { status })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderBody {
    Document,
    TooLarge,
    Loading,
    Failed,
    Missing,
}

pub fn reader_body_kind(message: &MessageSummary) -> ReaderBody {
    match &message.body {
        Some(MessageBody::Document(_)) => ReaderBody::Document,
        Some(MessageBody::TooLarge) => ReaderBody::TooLarge,
        Some(MessageBody::Loading) => ReaderBody::Loading,
        Some(MessageBody::Failed(_)) => ReaderBody::Failed,
        None => ReaderBody::Missing,
    }
}

use pige_core::mail::FolderKind;
use pige_core::providers::{ProviderCapabilities, SignatureStatus};

use crate::app::App;
use crate::components::{self, ButtonVariant, PaneTone, collapsing_bar};
use crate::html_view;
use crate::icons;
use crate::message::Message;
use crate::theme::{self, TextRole};
use crate::{avatar_color, initials};

/// One toolbar / overflow-menu action.
struct ReaderAction {
    icon: char,
    label: &'static str,
    message: Message,
}

impl ReaderAction {
    fn icon_button(self) -> Element<'static, Message> {
        components::icon_button(self.icon, self.label, self.message)
    }

    fn menu_item(self) -> components::MenuItem {
        components::MenuItem::action(self.icon, self.label, self.message)
    }
}

/// Render the reader pane for the current selection. `width` is the pane's
/// width in points, used to decide how many actions fit before the overflow.
pub fn reader_pane<'a>(app: &'a App, width: f32) -> Element<'a, Message> {
    let Some(detail) = app.snapshot.selected_conversation.as_ref() else {
        return container(column![
            components::app_bar_actions(None, Vec::new(), None),
            components::empty_state(
                "No conversation selected",
                "Choose a message from the list to read it here."
            ),
        ])
        .width(Fill)
        .height(Fill)
        .style(components::pane_style(PaneTone::Surface))
        .into();
    };

    let primary = primary_actions(app);
    let fit = fit_action_count(primary.len(), width);
    let visible: Vec<Element<'static, Message>> = primary
        .into_iter()
        .take(fit)
        .map(ReaderAction::icon_button)
        .collect();
    let leading = Some(components::icon_button(
        icons::ARROW_BACK,
        "Back",
        Message::ConversationBack,
    ));
    let overflow = Some(components::icon_button(
        icons::MORE_VERT,
        "More",
        Message::OpenReaderMenu,
    ));
    let bar = components::app_bar_actions(leading, visible, overflow);

    let palette = theme::active();
    let collapsing = app.settings.collapse_app_bar;
    let inset = if collapsing {
        palette.metrics.app_bar_height
    } else {
        0.0
    };
    let body = conversation_body(detail, app, inset);
    let pane: Element<'a, Message> = if collapsing {
        // The bar floats over the message and scrolls away with it.
        let hidden = app.reader_bar.hidden(std::time::Instant::now());
        let floating = collapsing_bar::floating(bar, palette.metrics.app_bar_height, hidden);
        stack![body, floating].into()
    } else {
        column![bar, body].into()
    };
    container(pane)
        .width(Fill)
        .height(Fill)
        .style(components::pane_style(PaneTone::Surface))
        .into()
}

/// The actions available for the open conversation, most important first, so
/// the ones that do not fit are the least used.
fn primary_actions(app: &App) -> Vec<ReaderAction> {
    let Some(detail) = app.snapshot.selected_conversation.as_ref() else {
        return Vec::new();
    };
    let mut actions = Vec::new();
    let Some(context) = reader_context(app, &detail.account_id) else {
        return actions;
    };

    let archive = api::archive_available(
        &context.capabilities,
        context.current_kind,
        context.has_archive,
    );
    // A folder being present is not enough: the provider must actually
    // implement the mutation. Gmail reports a Trash label but cannot permanently
    // delete (its per-label UIDs cannot name a message's canonical home), so a
    // Trash folder alone must not offer "Delete permanently".
    let trash = context.capabilities.mutations.trash
        && context.has_trash
        && context.current_kind != FolderKind::Trash;
    let permanent = context.capabilities.mutations.permanent_delete
        && (context.current_kind == FolderKind::Trash || !context.has_trash);
    let read = detail
        .messages
        .first()
        .map(|message| message.flags.seen)
        .unwrap_or(true);

    if archive {
        actions.push(ReaderAction {
            icon: icons::ARCHIVE,
            label: "Archive",
            message: Message::ArchiveConversation,
        });
    }
    if trash {
        actions.push(ReaderAction {
            icon: icons::DELETE,
            label: "Delete",
            message: Message::TrashConversation,
        });
    } else if permanent {
        actions.push(ReaderAction {
            icon: icons::DELETE_FOREVER,
            label: "Delete permanently",
            message: Message::OpenDeleteConfirm,
        });
    }
    if read {
        actions.push(ReaderAction {
            icon: icons::MARK_UNREAD,
            label: "Mark unread",
            message: Message::MarkUnread,
        });
    }
    actions.push(ReaderAction {
        icon: icons::REPLY,
        label: "Reply",
        message: Message::Reply,
    });
    actions.push(ReaderAction {
        icon: icons::REPLY_ALL,
        label: "Reply all",
        message: Message::ReplyAll,
    });
    actions.push(ReaderAction {
        icon: icons::FORWARD,
        label: "Forward",
        message: Message::Forward,
    });
    actions
}

/// The overflow-only actions, after the primary ones that did not fit. Follows
/// Gmail's reader menu.
fn menu_extras(app: &App) -> Vec<ReaderAction> {
    let Some(detail) = app.snapshot.selected_conversation.as_ref() else {
        return Vec::new();
    };
    let mut extras = Vec::new();
    if move_targets(app, &detail.account_id) {
        extras.push(ReaderAction {
            icon: icons::LABEL,
            label: "Move to",
            message: Message::OpenMovePicker,
        });
    }
    if let Some(context) = reader_context(app, &detail.account_id)
        && context.has_junk
        && context.current_kind != FolderKind::Junk
    {
        extras.push(ReaderAction {
            icon: icons::REPORT,
            label: "Report spam",
            message: Message::ReportSpam,
        });
    }
    if detail
        .messages
        .first()
        .is_some_and(|message| !message.sender_email.trim().is_empty())
    {
        extras.push(ReaderAction {
            icon: icons::BLOCK,
            label: "Block sender",
            message: Message::BlockSender,
        });
    }
    extras.push(ReaderAction {
        icon: icons::PRINT,
        label: "Print",
        message: Message::PrintConversation,
    });
    extras
}

/// Whether the account has any folder other than the current one to move into.
fn move_targets(app: &App, account_id: &AccountId) -> bool {
    let Some(section) = app
        .snapshot
        .sections
        .iter()
        .find(|section| &section.account_id == account_id)
    else {
        return false;
    };
    let current = app.snapshot.selected_folder.as_ref();
    section
        .folders
        .iter()
        .any(|folder| current != Some(&folder.id))
}

/// The reader's overflow dropdown. Recomputes the split so the entries match
/// the visible bar, then hands them to the shared menu component.
pub fn reader_menu<'a>(app: &'a App, width: f32) -> Element<'a, Message> {
    let primary = primary_actions(app);
    let fit = fit_action_count(primary.len(), width);

    let mut items: Vec<components::MenuItem> = primary
        .into_iter()
        .skip(fit)
        .map(ReaderAction::menu_item)
        .collect();
    let extras = menu_extras(app);
    if !items.is_empty() && !extras.is_empty() {
        items.push(components::MenuItem::Divider);
    }
    items.extend(extras.into_iter().map(ReaderAction::menu_item));

    components::menu_overlay(
        items,
        components::MenuAnchor::TopRight,
        Message::CloseReaderMenu,
    )
}

/// How many icon actions fit in a bar `width` points wide, reserving room for
/// the back button, the overflow button and the bar's padding.
fn fit_action_count(total: usize, width: f32) -> usize {
    let palette = theme::active();
    if !width.is_finite() || width <= 0.0 {
        return 0;
    }
    let reserved = palette.metrics.touch_target * 2.0 + palette.space.xs * 2.0;
    let usable = (width - reserved).max(0.0);
    let per_action = palette.metrics.touch_target + palette.space.xs;
    (((usable / per_action).floor()) as usize).min(total)
}

/// The capabilities and special-folder availability for the open conversation.
struct ReaderContext {
    capabilities: ProviderCapabilities,
    current_kind: FolderKind,
    has_archive: bool,
    has_trash: bool,
    has_junk: bool,
}

fn reader_context(app: &App, account_id: &AccountId) -> Option<ReaderContext> {
    let section = app
        .snapshot
        .sections
        .iter()
        .find(|section| &section.account_id == account_id)?;
    let current_kind = app
        .snapshot
        .selected_folder
        .as_ref()
        .and_then(|folder| {
            section
                .folders
                .iter()
                .find(|candidate| &candidate.id == folder)
        })
        .map(|folder| folder.kind)
        .unwrap_or(FolderKind::Inbox);
    Some(ReaderContext {
        capabilities: section.capabilities,
        current_kind,
        has_archive: section
            .folders
            .iter()
            .any(|folder| folder.kind == FolderKind::Archive),
        has_trash: section
            .folders
            .iter()
            .any(|folder| folder.kind == FolderKind::Trash),
        has_junk: section
            .folders
            .iter()
            .any(|folder| folder.kind == FolderKind::Junk),
    })
}

/// The "Move to folder" picker, listing the current account's other folders.
pub fn move_picker_modal<'a>(app: &'a App) -> Element<'a, Message> {
    let Some(detail) = app.snapshot.selected_conversation.as_ref() else {
        return space().into();
    };
    let Some(section) = app
        .snapshot
        .sections
        .iter()
        .find(|section| section.account_id == detail.account_id)
    else {
        return space().into();
    };
    let current = app.snapshot.selected_folder.as_ref();
    let items = section
        .folders
        .iter()
        .filter(|folder| current != Some(&folder.id))
        .map(|folder| {
            (
                folder.name.clone(),
                Message::MoveConversation(folder.id.clone()),
            )
        })
        .collect();
    components::picker_dialog(
        "Move to folder",
        items,
        "No other folders to move to.",
        Message::CloseMovePicker,
    )
}

/// The permanent-delete confirmation dialog.
pub fn delete_confirm_modal<'a>() -> Element<'a, Message> {
    components::confirm(
        "Delete permanently?",
        "This permanently deletes the conversation and cannot be undone.",
        "Delete",
        true,
        Message::ConfirmDelete,
        Message::CancelDeleteConfirm,
    )
}

/// The scrollable reader content for one conversation.
/// `inset` is the height of a floating app bar the content starts below.
fn conversation_body<'a>(
    detail: &'a ConversationDetail,
    app: &'a App,
    inset: f32,
) -> Element<'a, Message> {
    let palette = theme::active();
    let mut content = column![].spacing(0).width(Fill);
    if inset > 0.0 {
        content = content.push(collapsing_bar::inset(inset));
    }
    let scroller = |content| components::scroller_reporting(content, Message::ReaderScrolled);

    // Subject and sender summary.
    content = content.push(header(detail));

    let Some(latest) = detail.messages.first() else {
        return scroller(content);
    };

    if let Some(badge) = signature_badge(latest.signature) {
        let color = if badge.is_error() {
            palette.error
        } else if badge.is_positive() {
            palette.primary
        } else {
            palette.on_surface_variant
        };
        content = content.push(components::inset_line(components::role_text(
            badge.label().to_string(),
            TextRole::LabelMedium,
            color,
        )));
    }

    // Body, or a clear state when it is unavailable. Remote images remain
    // "[image blocked]" placeholders: v1 fetches no remote bytes.
    match reader_body_kind(latest) {
        ReaderBody::Loading => {
            content = content.push(components::loading());
        }
        ReaderBody::Document => match app.html_view(&latest.id) {
            crate::html_render::HtmlView::Pending => {
                content = content.push(components::loading());
            }
            crate::html_render::HtmlView::Page(outcome) => {
                content = content.push(rendered_page_bar(latest, outcome));
                content = content.push(
                    container(crate::components::html_page::html_page(
                        outcome.page.clone(),
                        Message::HtmlTap,
                    ))
                    .width(Fill)
                    .padding([palette.space.xs, palette.space.lg]),
                );
                if outcome.page.truncated {
                    content = content.push(components::inset_line(components::supporting_text(
                        "This message is very long; the rest is shown in the simplified view.",
                    )));
                }
            }
            crate::html_render::HtmlView::Simplified => {
                let Some(MessageBody::Document(document)) = &latest.body else {
                    unreachable!()
                };
                if let Some(bar) = simplified_bar(app, latest) {
                    content = content.push(bar);
                }
                content = content.push(
                    container(html_view::document(document, Message::OpenUrl))
                        .width(Fill)
                        .padding([palette.space.xs, palette.space.lg]),
                );
            }
        },
        ReaderBody::TooLarge => {
            content = content.push(body_note(TOO_LARGE));
        }
        ReaderBody::Failed => {
            let reason = match &latest.body {
                Some(MessageBody::Failed(reason)) => reason.as_str(),
                _ => "the message could not be opened",
            };
            content = content.push(body_note(failed_copy(reason)));
        }
        ReaderBody::Missing => {
            content = content.push(body_note(
                "This message has no readable body, or it could not be loaded.",
            ));
        }
    }

    // One chip per user-visible attachment. Metadata is stored when the body
    // is fetched; a cached pre-v3 body has no metadata and shows no chips.
    if !latest.attachments.is_empty() {
        content = content.push(attachment_chips(latest));
    }

    // Earlier messages (collapsed; empty until threading).
    if detail.messages.len() > 1 {
        content = content.push(earlier_messages(detail, app));
    }

    scroller(content)
}

/// The strip above a rendered page: remote-image opt-in and the switch to
/// the simplified view.
fn rendered_page_bar<'a>(
    latest: &'a MessageSummary,
    outcome: &'a crate::html_render::HtmlOutcome,
) -> Element<'a, Message> {
    let palette = theme::active();
    let mut bar = row![].spacing(palette.space.sm).align_y(Alignment::Center);
    if outcome.remote_images > 0 && !outcome.remote_loaded {
        let note = if pige_core::api::render::remote_images_supported() {
            format!("{} images hidden", outcome.remote_images)
        } else {
            format!("{} images not loaded", outcome.remote_images)
        };
        bar = bar.push(components::supporting_text(note));
        if pige_core::api::render::remote_images_supported() {
            bar = bar.push(components::chip(
                "Load images",
                false,
                Message::HtmlLoadRemote(latest.id.clone()),
            ));
        }
    }
    bar = bar.push(space::horizontal());
    // Short labels: the note and both chips must fit across a phone.
    bar = bar.push(components::chip(
        "Simplified",
        false,
        Message::HtmlToggleSimplified(latest.id.clone()),
    ));
    container(bar)
        .width(Fill)
        .padding([palette.space.xs, palette.space.lg])
        .into()
}

/// The strip above the simplified view, when the user switched away from a
/// rendering engine or the engine failed.
fn simplified_bar<'a>(app: &'a App, latest: &'a MessageSummary) -> Option<Element<'a, Message>> {
    crate::html_render::engine_for(app.settings.html_engine)?;
    let palette = theme::active();
    let failure = app.html_failure(&latest.id);
    if !app.html.simplified.contains(&latest.id) && failure.is_none() {
        return None;
    }
    let mut bar = row![].spacing(palette.space.sm).align_y(Alignment::Center);
    if let Some(reason) = failure {
        bar = bar.push(components::supporting_text(format!(
            "Could not render this message: {reason}"
        )));
    }
    bar = bar.push(space::horizontal());
    bar = bar.push(components::chip(
        if failure.is_some() {
            "Try again"
        } else {
            "Original view"
        },
        false,
        Message::HtmlToggleSimplified(latest.id.clone()),
    ));
    Some(
        container(bar)
            .width(Fill)
            .padding([palette.space.xs, palette.space.lg])
            .into(),
    )
}

/// Subject line plus the newest message's sender summary.
fn header<'a>(detail: &'a ConversationDetail) -> Element<'a, Message> {
    let palette = theme::active();
    let subject = if detail.subject.trim().is_empty() {
        "(no subject)"
    } else {
        detail.subject.as_str()
    };

    let mut column_el = column![].spacing(palette.space.xs).width(Fill);
    column_el = column_el.push(components::role_text(
        subject.to_string(),
        TextRole::TitleLarge,
        palette.on_surface,
    ));

    if let Some(latest) = detail.messages.first() {
        let sender = if latest.sender.trim().is_empty() {
            "Unknown sender"
        } else {
            latest.sender.as_str()
        };
        let avatar = components::avatar(
            &initials(sender),
            avatar_color(sender),
            palette.metrics.avatar_size,
        );
        let mut meta = column![].spacing(0);
        meta = meta.push(components::role_text(
            sender.to_string(),
            TextRole::TitleMedium,
            palette.on_surface,
        ));
        if !latest.to.is_empty() {
            meta = meta.push(components::role_text(
                format!("To {}", latest.to),
                TextRole::BodySmall,
                palette.on_surface_variant,
            ));
        }
        let date = crate::format_full_date(latest.date);
        if !date.is_empty() {
            meta = meta.push(components::role_text(
                date,
                TextRole::BodySmall,
                palette.on_surface_variant,
            ));
        }
        column_el = column_el.push(
            row![avatar, meta]
                .spacing(palette.space.sm)
                .align_y(Alignment::Center),
        );
    }

    container(column_el)
        .width(Fill)
        .padding(iced::Padding {
            top: palette.space.lg,
            right: palette.space.lg,
            bottom: palette.space.sm,
            left: palette.space.lg,
        })
        .into()
}

/// Pictures the preview dialog can decode.
fn is_previewable_image(content_type: &str) -> bool {
    matches!(
        content_type.to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

/// A received picture shown at a readable size, with the usual ways out: open
/// it in the system viewer, or close.
pub fn attachment_preview_modal<'a>(
    preview: &'a crate::app::AttachmentPreview,
) -> Element<'a, Message> {
    let picture = iced::widget::image(preview.handle.clone())
        .width(Fill)
        .height(Length::Fixed(420.0))
        .content_fit(iced::ContentFit::Contain);
    components::dialog_sized(
        &preview.filename,
        picture.into(),
        vec![
            components::button(
                "Open",
                ButtonVariant::Text,
                Message::OpenAttachment(preview.message.clone(), preview.part.clone()),
            ),
            components::button(
                "Close",
                ButtonVariant::Text,
                Message::CloseAttachmentPreview,
            ),
        ],
        720.0,
    )
}

/// One attachment chip per MIME part. Tapping asks the core to download (if
/// needed), cache, and open the file through the platform opener; the chip's
/// "Save…" action opens a native save dialog instead. A trailing "Save all"
/// writes every attachment into one user-chosen folder.
fn attachment_chips<'a>(message: &'a MessageSummary) -> Element<'a, Message> {
    let palette = theme::active();
    let mut section = column![].spacing(palette.space.xs).width(Fill);
    let mut chips = column![].spacing(palette.space.xs).width(Fill);
    for attachment in &message.attachments {
        chips = chips.push(components::attachment_chip(
            &attachment.filename,
            attachment.size,
            Message::OpenAttachment(message.id.clone(), attachment.part_id.clone()),
            Message::SaveAttachmentAs {
                message: message.id.clone(),
                part: attachment.part_id.clone(),
                filename: attachment.filename.clone(),
                content_type: attachment.content_type.clone(),
            },
            is_previewable_image(&attachment.content_type).then(|| Message::PreviewAttachment {
                message: message.id.clone(),
                part: attachment.part_id.clone(),
                filename: attachment.filename.clone(),
            }),
        ));
    }
    section = section.push(chips);
    section = section.push(components::button(
        "Save all",
        ButtonVariant::Text,
        Message::SaveAllAttachments(message.id.clone()),
    ));
    container(section)
        .width(Fill)
        .padding([palette.space.xs, palette.space.lg])
        .into()
}

/// The expandable earlier-message section.
fn earlier_messages<'a>(detail: &'a ConversationDetail, app: &'a App) -> Element<'a, Message> {
    let palette = theme::active();

    let mut section = column![components::button(
        "Earlier messages",
        ButtonVariant::Text,
        Message::ToggleEarlier
    ),]
    .spacing(0)
    .width(Fill);

    if app.reader_expanded {
        for earlier in detail.messages.iter().skip(1) {
            section = section.push(earlier_message(earlier));
        }
    }

    container(section)
        .width(Fill)
        .padding([palette.space.sm, palette.space.lg])
        .into()
}

/// One earlier message inside the expanded section: sender, date, and its
/// cached body. A body that was never downloaded shows the snippet plus a short
/// "Load message" action rather than a blank or dead control.
const TOO_LARGE: &str = "This message is too large to display.";

fn failed_copy(reason: &str) -> String {
    format!("This message could not be opened: {reason}")
}

/// A padded line standing in for a body that cannot be shown.
fn body_note<'a>(value: impl Into<String>) -> Element<'a, Message> {
    let palette = theme::active();
    container(components::role_text(
        value,
        TextRole::BodyMedium,
        palette.on_surface_variant,
    ))
    .width(Fill)
    .padding(palette.space.lg)
    .into()
}

fn earlier_message<'a>(message: &'a MessageSummary) -> Element<'a, Message> {
    let palette = theme::active();
    let sender = if message.sender.trim().is_empty() {
        "Unknown sender".to_string()
    } else {
        message.sender.clone()
    };
    let date = crate::format_full_date(message.date);

    let mut meta = row![].spacing(palette.space.sm).align_y(Alignment::Center);
    meta = meta.push(components::role_text(
        sender,
        TextRole::TitleSmall,
        palette.on_surface,
    ));
    if !date.is_empty() {
        meta = meta.push(components::role_text(
            date,
            TextRole::BodySmall,
            palette.on_surface_variant,
        ));
    }

    let mut card = column![].spacing(palette.space.xs).width(Fill);
    card = card.push(meta);
    match &message.body {
        Some(MessageBody::Loading) => {
            card = card.push(components::role_text(
                "Downloading…",
                TextRole::LabelSmall,
                palette.on_surface_variant,
            ));
        }
        Some(MessageBody::Document(document)) => {
            card = card.push(html_view::document(document, Message::OpenUrl));
            if !message.attachments.is_empty() {
                card = card.push(attachment_chips(message));
            }
        }
        Some(MessageBody::TooLarge) => {
            card = card.push(components::role_text(
                TOO_LARGE,
                TextRole::BodySmall,
                palette.on_surface_variant,
            ));
        }
        Some(MessageBody::Failed(reason)) => {
            card = card.push(components::role_text(
                failed_copy(reason),
                TextRole::BodySmall,
                palette.on_surface_variant,
            ));
            card = card.push(components::button(
                "Try again",
                ButtonVariant::Text,
                Message::LoadBody(message.id.clone()),
            ));
        }
        None => {
            if !message.snippet.trim().is_empty() {
                card = card.push(components::role_text(
                    message.snippet.clone(),
                    TextRole::BodySmall,
                    palette.on_surface_variant,
                ));
            }
            card = card.push(components::button(
                "Load message",
                ButtonVariant::Text,
                Message::LoadBody(message.id.clone()),
            ));
        }
    }

    container(card)
        .width(Fill)
        .padding(palette.space.sm)
        .style(move |_| container::Style {
            background: Some(palette.surface_container.into()),
            border: iced::border::rounded(palette.radius.sm),
            ..Default::default()
        })
        .into()
}

#[cfg(test)]
mod tests;

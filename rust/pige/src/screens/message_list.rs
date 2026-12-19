//! The conversation list, with pull-to-refresh and paging.

use iced::widget::{column, container};
use iced::{Element, Fill, Length};
use pige_core::mail::FolderKind;
use pige_core::settings::ListStyle;

use crate::app::{
    App, account_color, account_for_folder, avatar_color, format_list_date, initials, row_view,
};
use crate::components::elastic_scroll::{self, Policy};
use crate::components::{self, ButtonVariant, ListRow, PaneTone};
use crate::icons;
use crate::layout::{self, Breakpoint};
use crate::message::Message;
use crate::screens::search;
use crate::theme;

/// The list pane. Compact shows it alone; medium and expanded share the width
/// with the reader.
pub fn list_pane<'a>(
    app: &'a App,
    breakpoint: Breakpoint,
    reader_visible: bool,
) -> Element<'a, Message> {
    let palette = theme::active();
    let leading = (breakpoint != Breakpoint::Expanded)
        .then(|| components::icon_button(icons::MENU, "Open navigation", Message::ToggleDrawer));
    // While any sync runs, the refresh button becomes a spinner; this shows
    // Syncing without shifting the list (only a pull moves the list).
    let mut actions: Vec<Element<'a, Message>> = Vec::new();
    if app.syncing() {
        actions.push(components::toolbar_spinner(app.spin_phase as f32));
    } else {
        actions.push(components::icon_button(
            icons::REFRESH,
            "Sync now",
            Message::SyncNow,
        ));
    }
    if has_unread(app) && !drafts_selected(app) && !search::is_active(app) {
        actions.push(components::icon_button(
            icons::DONE_ALL,
            "Mark all read",
            Message::MarkAllRead,
        ));
    }
    actions.push(components::icon_button(
        icons::SEARCH,
        "Search",
        Message::OpenSearch,
    ));
    actions.push(components::icon_button(
        icons::EDIT,
        "Compose",
        Message::Compose,
    ));

    let mut pane = column![].spacing(0).width(Fill).height(Fill);
    pane = pane.push(components::app_bar(folder_title(app), leading, actions));
    if app.search_open {
        pane = pane.push(
            container(search::controls(app))
                .padding(iced::Padding {
                    top: 0.0,
                    right: palette.space.lg,
                    bottom: palette.space.md,
                    left: palette.space.lg,
                })
                .width(Fill),
        );
    }

    if search::is_active(app) {
        // The empty state fills the pane itself; only real rows scroll.
        pane = pane.push(match search::results(app) {
            Some(rows) => components::scroller(rows),
            None => components::empty_state(
                "No results",
                "Try a different word, or widen the search scope.",
            ),
        });
    } else if drafts_selected(app) {
        let drafts = selected_drafts(app);
        if drafts.is_empty() {
            pane = pane.push(components::empty_state(
                "No drafts",
                "Messages you save as drafts appear here.",
            ));
        } else {
            pane = pane.push(components::scroller(draft_rows(
                &drafts,
                app.settings.list_style,
            )));
        }
    } else if app.snapshot.conversations.is_empty() {
        let (title, body) = folder_empty_copy(app);
        pane = pane.push(components::empty_state(&title, &body));
    } else {
        let style = app.settings.list_style;
        let mut rows = column![]
            .spacing(if style == ListStyle::Cards {
                palette.space.sm
            } else {
                0.0
            })
            .width(Fill);
        let last = app.snapshot.conversations.len().saturating_sub(1);
        for (index, conversation) in app.snapshot.conversations.iter().enumerate() {
            let row = row_view(
                conversation,
                account_color(&app.snapshot, &conversation.account_id),
            );
            let message = Message::OpenConversation(conversation.thread_id.clone());
            let row = match style {
                ListStyle::Cards => components::list_row_card(row, message),
                _ => components::list_row(row, message),
            };
            rows = rows.push(elastic_scroll::row(row, &app.list_motion));
            if style == ListStyle::Divider && index < last {
                rows = rows.push(components::horizontal_divider());
            }
        }
        if app.snapshot.has_more {
            rows = rows.push(
                container(components::button(
                    "Load older",
                    ButtonVariant::Text,
                    Message::LoadOlder,
                ))
                .padding(palette.space.md)
                .center_x(Fill),
            );
        }

        let rows: Element<'a, Message> = if style == ListStyle::Cards {
            container(rows)
                .padding([palette.space.md, palette.space.lg])
                .width(Fill)
                .into()
        } else {
            rows.into()
        };
        let scroller = components::scroller(elastic_scroll::content(rows, &app.list_motion));
        let scroller = components::pull_refresh::wrap(scroller, Message::Refresh);
        pane = pane.push(elastic_scroll::wrap(
            scroller,
            app.list_motion.clone(),
            // Pull-to-refresh owns the top edge; the bounce still handles the
            // bottom edge.
            Policy::PullToRefresh,
        ));
    }

    let width = if reader_visible {
        Length::Fixed(layout::LIST_WIDTH)
    } else {
        Length::Fill
    };
    container(pane)
        .width(width)
        .height(Fill)
        .style(components::pane_style(PaneTone::Surface))
        .into()
}

fn selected_folder_kind(app: &App) -> Option<FolderKind> {
    let id = app.snapshot.selected_folder.as_ref()?;
    app.snapshot
        .sections
        .iter()
        .flat_map(|section| section.folders.iter())
        .find(|folder| &folder.id == id)
        .map(|folder| folder.kind)
}

fn drafts_selected(app: &App) -> bool {
    selected_folder_kind(app) == Some(FolderKind::Drafts)
}

fn selected_drafts(app: &App) -> Vec<&pige_core::send::OutboxEntry> {
    let account = app
        .snapshot
        .selected_folder
        .as_ref()
        .and_then(|folder| account_for_folder(&app.snapshot, folder));
    app.snapshot
        .drafts
        .iter()
        .filter(|draft| match &account {
            Some(account) => &draft.message.account_id == account,
            None => true,
        })
        .collect()
}

fn draft_rows<'a>(
    drafts: &[&'a pige_core::send::OutboxEntry],
    style: ListStyle,
) -> Element<'a, Message> {
    let palette = theme::active();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64);
    let mut rows = column![]
        .spacing(if style == ListStyle::Cards {
            palette.space.sm
        } else {
            0.0
        })
        .width(Fill);
    let last = drafts.len().saturating_sub(1);
    for (index, draft) in drafts.iter().enumerate() {
        let recipient = draft
            .message
            .to
            .first()
            .map(|address| address.display_name())
            .unwrap_or_else(|| "Draft".to_string());
        let subject = if draft.message.subject.trim().is_empty() {
            "(no subject)".to_string()
        } else {
            draft.message.subject.clone()
        };
        let snippet = draft
            .message
            .body
            .lines()
            .find(|line| !line.trim().is_empty())
            .map(|line| line.chars().take(120).collect::<String>())
            .unwrap_or_default();
        let row = ListRow {
            initials: initials(&recipient),
            avatar_color: avatar_color(&recipient),
            sender: recipient,
            date: format_list_date(now, draft.updated_at),
            subject,
            snippet,
            unread: false,
            has_attachment: false,
            count: 0,
            account_color: None,
        };
        let message = Message::OpenDraft(draft.id.clone());
        rows = rows.push(match style {
            ListStyle::Cards => components::list_row_card(row, message),
            _ => components::list_row(row, message),
        });
        if style == ListStyle::Divider && index < last {
            rows = rows.push(components::horizontal_divider());
        }
    }
    if style == ListStyle::Cards {
        container(rows)
            .padding([palette.space.md, palette.space.lg])
            .width(Fill)
            .into()
    } else {
        rows.into()
    }
}

/// Whether the current view has anything for "Mark all read" to do: an unread
/// row on screen, or an unread count on the selected folder (older unread mail
/// may be below the loaded page).
fn has_unread(app: &App) -> bool {
    if app.snapshot.conversations.iter().any(|row| row.unread) {
        return true;
    }
    match &app.snapshot.selected_folder {
        Some(id) => app
            .snapshot
            .sections
            .iter()
            .flat_map(|section| section.folders.iter())
            .any(|folder| &folder.id == id && folder.unread > 0),
        None => app.snapshot.unified_inbox_unread > 0,
    }
}

fn folder_title(app: &App) -> &str {
    app.snapshot
        .selected_folder
        .as_ref()
        .and_then(|id| {
            app.snapshot
                .sections
                .iter()
                .flat_map(|section| section.folders.iter())
                .find(|folder| &folder.id == id)
        })
        .map_or("All inboxes", |folder| folder.name.as_str())
}

/// Copy for an empty conversation list. A sync failure is not an empty folder:
/// a locked Proton mailbox (keys are not in memory after a restart) must read
/// as a prompt to unlock, never as "nothing here".
fn folder_empty_copy(app: &App) -> (String, String) {
    if app.snapshot.accounts.is_empty() {
        return (
            "No accounts yet".to_string(),
            "Open Settings, then Accounts, to connect your first mailbox.".to_string(),
        );
    }
    if let pige_core::api::SyncStatus::Error(error) = &app.snapshot.status {
        let locked = error.to_ascii_lowercase().contains("unlock");
        return (
            if locked {
                "Mailbox locked"
            } else {
                "Mail could not be synchronized"
            }
            .to_string(),
            if locked {
                "Unlock this mailbox by reconnecting the account. Open Accounts and choose Reconnect; cached mail stays available."
                    .to_string()
            } else {
                format!("{error} Open Accounts to reconnect; cached mail stays available.")
            },
        );
    }
    (
        "Nothing here".to_string(),
        "This folder is empty, or its first sync has not finished.".to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use pige_core::api::{ModelSnapshot, SyncStatus};

    fn app_with_status(status: SyncStatus) -> App {
        let mut app = App::for_test();
        app.snapshot = ModelSnapshot {
            accounts: vec![pige_core::api::AccountSummary {
                id: pige_core::account::AccountId("proton".to_string()),
                label: "Proton".to_string(),
                email: "alice@proton.me".to_string(),
                unread: 0,
                color: "#00897b".to_string(),
                learning_paused: false,
                contact_sources: Vec::new(),
                provider: "proton".to_string(),
                available: true,
                unavailable_reason: None,
            }],
            status,
            ..ModelSnapshot::default()
        };
        app
    }

    #[test]
    fn mailbox_locked_prompts_unlock_not_empty_inbox() {
        let app = app_with_status(SyncStatus::Error(
            "Proton: unlock the Proton mailbox to continue".to_string(),
        ));
        let (title, body) = folder_empty_copy(&app);
        assert_eq!(title, "Mailbox locked");
        let body = body.to_ascii_lowercase();
        assert!(
            body.contains("unlock") && body.contains("reconnect"),
            "the prompt tells the user how to unlock: {body}"
        );
        assert!(
            !body.contains("folder is empty"),
            "a locked mailbox must never be presented as an ordinary empty inbox: {body}"
        );
    }
}

//! The navigation rail and compact/medium drawer.

use iced::widget::{column, container, space};
use iced::{Element, Fill};

use crate::app::{App, sections};
use crate::components::{self, FolderView, PaneTone};
use crate::layout;
use crate::message::Message;
use crate::theme;

/// The pinned unified-inbox entry, one collapsible group per account, then
/// Settings (which also holds account management). The account groups scroll;
/// Settings stays pinned.
pub fn navigation<'a>(app: &'a App) -> Element<'a, Message> {
    let palette = theme::active();
    let mut body = column![].spacing(0).width(Fill);
    body = body.push(components::folder_row(
        FolderView {
            name: "All inboxes".to_string(),
            kind: components::FolderKind::All,
            unread: app.snapshot.unified_inbox_unread,
        },
        app.snapshot.unified_selected,
        Message::SelectAllInboxes,
    ));

    for section in sections(&app.snapshot, &app.collapsed) {
        let collapsed = app.collapsed.contains(&section.account_id);
        body = body.push(components::section_header(
            &section.label,
            collapsed,
            section.unread,
            Message::ToggleAccount(section.account_id.clone()),
        ));
        let row = |folder: &crate::app::SectionFolder| {
            let selected = app.snapshot.selected_folder.as_ref() == Some(&folder.id);
            components::folder_row(
                folder.view.clone(),
                selected,
                Message::SelectFolder(folder.id.clone()),
            )
        };
        for folder in &section.folders {
            body = body.push(row(folder));
        }
        // Folders not opened in the last week fold under "More".
        if !section.more.is_empty() {
            let open = app.more_open.contains(&section.account_id);
            body = body.push(components::folder_row(
                FolderView {
                    name: if open { "Less" } else { "More" }.to_string(),
                    kind: if open {
                        components::FolderKind::Less
                    } else {
                        components::FolderKind::More
                    },
                    unread: 0,
                },
                false,
                Message::ToggleMoreFolders(section.account_id.clone()),
            ));
            if open {
                for folder in &section.more {
                    body = body.push(row(folder));
                }
            }
        }
    }

    let body = components::scroller(body);

    let nav = column![
        space().height(palette.space.md),
        body,
        components::folder_row(
            FolderView {
                name: "Settings".to_string(),
                kind: components::FolderKind::Settings,
                unread: 0,
            },
            false,
            Message::Settings,
        ),
    ]
    .spacing(0)
    .width(Fill)
    .height(Fill);

    container(nav)
        .width(layout::NAV_WIDTH)
        .height(Fill)
        .padding([0.0, palette.space.sm])
        .style(components::pane_style(PaneTone::Navigation))
        .into()
}

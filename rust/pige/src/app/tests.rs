use super::*;

use pige_core::api::{AccountSection, FolderSummary, ModelSnapshot, SyncStatus};
use pige_core::mail::{FolderId, ThreadId};
use pige_core::search::{SearchHit, SearchScope};

#[test]
fn syncing_tracks_the_sync_status() {
    let mut app = App::for_test();
    assert!(!app.syncing());
    app.snapshot.status = SyncStatus::Syncing;
    assert!(app.syncing());
    app.snapshot.status = SyncStatus::Idle;
    assert!(!app.syncing());
}

#[test]
fn initials_use_first_and_last_words() {
    assert_eq!(initials("Ada Lovelace"), "AL");
    assert_eq!(initials("ada@example.com"), "A");
    assert_eq!(initials("  grace   brewster  hopper  "), "GH");
    assert_eq!(initials(""), "?");
}

#[test]
fn avatar_color_is_stable_for_an_address() {
    assert_eq!(
        avatar_color("ada@example.com"),
        avatar_color("ada@example.com")
    );
    assert_ne!(
        avatar_color("ada@example.com"),
        avatar_color("grace@example.com")
    );
}

#[test]
fn list_dates_show_time_today_and_year_for_old_mail() {
    // 2026-03-08 12:00 UTC, a Sunday.
    let now = 1_772_971_200;
    // 2026-03-08 09:00 UTC.
    let today_9am = 1_772_960_400;
    // 2026-03-02 09:00 UTC, the Monday six days earlier.
    let six_days_ago = 1_772_442_000;
    // 2025-03-04 09:00 UTC.
    let last_year = 1_741_078_800;

    let utc = |_| 0;
    assert_eq!(format_list_date_in(now, today_9am, utc), "09:00");
    assert_eq!(format_list_date_in(now, six_days_ago, utc), "Mon");
    assert_eq!(format_list_date_in(now, last_year, utc), "2025-03-04");
}

#[test]
fn list_dates_use_the_local_offset() {
    // 2026-03-08 12:00 UTC is 22:30 in Adelaide (UTC+10:30 in March).
    let now = 1_772_971_200;
    let adelaide = |_| 37_800;
    assert_eq!(format_list_date_in(now, now, adelaide), "22:30");
    // 2026-03-08 15:00 UTC is already the 9th in Adelaide: "today"
    // follows the local calendar, not UTC's.
    let later = now + 3 * 3_600;
    assert_eq!(format_list_date_in(later, later, adelaide), "01:30");
    assert_eq!(format_list_date_in(later, now, adelaide), "Sun");
}

fn folder(id: &str, name: &str, kind: CoreFolderKind, unread: u32) -> FolderSummary {
    FolderSummary {
        id: FolderId(id.into()),
        name: name.into(),
        kind,
        unread,
        recent: true,
    }
}

fn two_accounts() -> ModelSnapshot {
    ModelSnapshot {
        sections: vec![
            AccountSection {
                account_id: AccountId("personal".into()),
                label: "Personal".into(),
                email: "ada@example.com".into(),
                unread: 5,
                capabilities: Default::default(),
                folders: vec![
                    folder("p-inbox", "Inbox", CoreFolderKind::Inbox, 3),
                    folder("p-sent", "Sent", CoreFolderKind::Sent, 0),
                ],
            },
            AccountSection {
                account_id: AccountId("work".into()),
                label: "Work".into(),
                email: "grace@example.com".into(),
                unread: 2,
                capabilities: Default::default(),
                folders: vec![folder("w-inbox", "Inbox", CoreFolderKind::Inbox, 2)],
            },
        ],
        ..ModelSnapshot::default()
    }
}

#[test]
fn collapsed_accounts_hide_their_folders() {
    let snapshot = two_accounts();
    let collapsed = HashSet::from([AccountId("personal".into())]);

    let views = sections(&snapshot, &collapsed);

    assert_eq!(views[0].label, "Personal");
    assert_eq!(views[0].unread, 5);
    assert!(views[0].folders.is_empty());
    assert_eq!(views[1].folders.len(), 1);
}

#[test]
fn two_accounts_render_in_user_order_with_labels_and_rollups() {
    let collapsed = HashSet::new();

    let views = sections(&two_accounts(), &collapsed);

    assert_eq!(views.len(), 2);
    assert_eq!(views[0].label, "Personal");
    assert_eq!(views[0].unread, 5);
    assert_eq!(views[0].folders.len(), 2);
    assert_eq!(views[0].folders[0].id, FolderId("p-inbox".into()));
    assert_eq!(views[0].folders[0].view.name, "Inbox");
    assert_eq!(views[0].folders[0].view.unread, 3);
    assert_eq!(views[1].label, "Work");
    assert_eq!(views[1].unread, 2);
    assert_eq!(views[1].folders.len(), 1);
}

#[test]
fn folders_not_recently_opened_go_under_more_unless_selected() {
    let mut snapshot = two_accounts();
    snapshot.sections[0].folders[1].recent = false;
    snapshot.selected_folder = None;

    let views = sections(&snapshot, &HashSet::new());
    assert_eq!(views[0].folders.len(), 1);
    assert_eq!(views[0].more.len(), 1);

    // The open folder stays listed even when it is not recent.
    snapshot.selected_folder = Some(snapshot.sections[0].folders[1].id.clone());
    let views = sections(&snapshot, &HashSet::new());
    assert_eq!(views[0].folders.len(), 2);
    assert!(views[0].more.is_empty());
}

#[test]
fn unified_selection_clears_the_account_selection() {
    let mut snapshot = two_accounts();
    snapshot.unified_selected = true;
    snapshot.selected_folder = None;

    assert!(snapshot.unified_selected);
    assert_eq!(selection_account(&snapshot), None);

    snapshot.unified_selected = false;
    snapshot.selected_folder = Some(FolderId("w-inbox".into()));
    assert_eq!(selection_account(&snapshot), Some(AccountId("work".into())));
}

#[test]
fn conversation_summaries_become_list_rows() {
    let conversation = CoreConversationSummary {
        thread_id: ThreadId("thread".into()),
        account_id: AccountId("personal".into()),
        subject: "Notes on the analytical engine".into(),
        sender: "Ada Lovelace".into(),
        snippet: "The engine might compose elaborate music.".into(),
        date: 1_772_960_400,
        unread: true,
        message_count: 3,
        has_attachments: true,
    };

    let account = Color::from_rgb8(0x00, 0x89, 0x7b);
    let row = row_view(&conversation, Some(account));

    assert_eq!(row.initials, "AL");
    assert_eq!(row.sender, "Ada Lovelace");
    assert_eq!(row.subject, "Notes on the analytical engine");
    assert_eq!(row.snippet, "The engine might compose elaborate music.");
    assert!(row.unread);
    assert!(row.has_attachment);
    assert_eq!(row.count, 3);
    assert_eq!(row.account_color, Some(account));
    assert!(!row.date.is_empty());
}

#[test]
fn system_scale_adjusts_the_layout_size_inversely() {
    let mut app = App::for_test();
    app.size = Size::new(900.0, 700.0);

    app.apply_system_scale(1.5);
    assert_eq!(app.scale, 1.5);
    assert!((app.size.width - 600.0).abs() < 0.01, "{:?}", app.size);
    assert!((app.size.height - 700.0 / 1.5).abs() < 0.01);

    app.apply_system_scale(1.0);
    assert_eq!(app.scale, 1.0);
    assert!((app.size.width - 900.0).abs() < 0.01);
}

#[test]
fn showing_a_toast_replaces_the_previous_one() {
    let mut toast = Toast::default();
    let first = toast.show("one".to_string());
    assert_eq!(toast.current.as_ref().unwrap().1, "one");
    let second = toast.show("two".to_string());
    assert_ne!(first, second);
    assert_eq!(toast.current.as_ref().unwrap().1, "two");
}

#[test]
fn expiry_only_clears_its_own_generation() {
    let mut toast = Toast::default();
    let first = toast.show("first".to_string());
    let second = toast.show("second".to_string());

    toast.expire(first);
    assert!(toast.current.is_some(), "a stale expiry must not dismiss");

    toast.expire(second);
    assert!(toast.current.is_none());
}

#[test]
fn snapshots_only_apply_to_the_matching_trimmed_query_and_scope() {
    let folder = SearchScope::Folder(FolderId("inbox".into()));
    let snapshot = ModelSnapshot {
        search_query: "cats".into(),
        search_scope: folder.clone(),
        search_results: vec![SearchHit {
            thread_id: ThreadId("thread".into()),
            account_id: AccountId("personal".into()),
            subject: "Cats".into(),
            sender: "Ada".into(),
            date: 1,
        }],
        ..ModelSnapshot::default()
    };

    assert!(snapshot_matches_search(&snapshot, "  cats  ", &folder));
    assert!(!snapshot_matches_search(
        &snapshot,
        "cats",
        &SearchScope::AllAccounts
    ));
    assert!(!snapshot_matches_search(&snapshot, "dogs", &folder));
    assert!(!snapshot_matches_search(
        &snapshot,
        "   ",
        &SearchScope::AllAccounts
    ));
}

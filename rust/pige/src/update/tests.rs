use super::*;

/// The pending save request is process-global; dispatch tests take this
/// lock so parallel tests cannot supersede each other's dialogs.
static DISPATCH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A bridge that records the requests the dispatch layer makes. The real
/// Android picker forwards these to `PigeBridge`.
#[derive(Default)]
struct FakePicker {
    calls: std::sync::Mutex<Vec<String>>,
    fail_launch: bool,
}

impl FakePicker {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl pige_core::platform::DocumentPicker for FakePicker {
    fn request_create_document(
        &self,
        request: &str,
        filename: &str,
        mime: &str,
    ) -> pige_core::platform::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("create {request} {filename} {mime}"));
        if self.fail_launch {
            Err("bridge down".into())
        } else {
            Ok(())
        }
    }

    fn request_open_tree(&self, request: &str) -> pige_core::platform::Result<()> {
        self.calls.lock().unwrap().push(format!("tree {request}"));
        Ok(())
    }

    fn write_to_uri(
        &self,
        uri: &str,
        name: &str,
        mime: &str,
        bytes: &[u8],
    ) -> pige_core::platform::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("write {uri} {name} {mime} {}", bytes.len()));
        Ok(())
    }
}

fn picker() -> std::sync::Arc<dyn pige_core::platform::DocumentPicker> {
    std::sync::Arc::new(FakePicker::default())
}

fn message_summary(id: &str, attachments: Vec<AttachmentPart>) -> api::MessageSummary {
    api::MessageSummary {
        id: MessageId(id.into()),
        sender: "Ada".into(),
        sender_email: "ada@example.com".into(),
        to: "Me".into(),
        date: 0,
        snippet: String::new(),
        flags: pige_core::mail::Flags::default(),
        has_attachments: !attachments.is_empty(),
        attachments,
        body: Some(api::MessageBody::Loading),
        signature: pige_core::providers::SignatureStatus::NotApplicable,
    }
}

#[test]
fn launching_the_saf_save_dialog_records_the_request_and_names_the_file() {
    let _guard = DISPATCH_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    crate::platform::clear_pending_save_for_test();
    let picker = std::sync::Arc::new(FakePicker::default());

    let task = open_attachment_save_dialog(
        picker.clone(),
        MessageId("m1".into()),
        "part-1".into(),
        "report.pdf".into(),
        "application/pdf".into(),
    );

    assert_eq!(task.units(), 0, "the picked target arrives as a core event");
    let (request, pending) = crate::platform::pending_save_for_test().expect("pending save");
    assert_eq!(
        pending,
        crate::platform::PendingSave::Single {
            message: MessageId("m1".into()),
            part: "part-1".into(),
            filename: "report.pdf".into(),
            content_type: "application/pdf".into(),
        }
    );
    assert_eq!(
        picker.calls(),
        vec![format!("create {request} report.pdf application/pdf")]
    );
}

#[test]
fn a_failed_launch_reports_an_error_and_records_nothing() {
    let _guard = DISPATCH_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    crate::platform::clear_pending_save_for_test();
    let picker = std::sync::Arc::new(FakePicker {
        fail_launch: true,
        ..FakePicker::default()
    });

    let task = open_attachment_save_dialog(
        picker,
        MessageId("m1".into()),
        "part-1".into(),
        "report.pdf".into(),
        "application/pdf".into(),
    );

    assert!(task.units() > 0, "the failure is surfaced as a message");
    assert!(crate::platform::pending_save_for_test().is_none());
}

#[test]
fn a_cancelled_picker_drops_the_pending_save_without_writing() {
    let _guard = DISPATCH_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    crate::platform::clear_pending_save_for_test();
    let picker = picker();
    let _ = open_attachment_save_dialog(
        picker.clone(),
        MessageId("m1".into()),
        "part-1".into(),
        "report.pdf".into(),
        "application/pdf".into(),
    );
    let (request, _) = crate::platform::pending_save_for_test().expect("pending save");

    let task = attachment_save_picked(Some(picker), request, None, None);

    assert_eq!(task.units(), 0, "a cancel writes nothing");
    assert!(crate::platform::pending_save_for_test().is_none());
}

#[test]
fn a_result_for_a_superseded_request_is_dropped_but_keeps_the_current_one() {
    let _guard = DISPATCH_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    crate::platform::clear_pending_save_for_test();
    let picker = picker();
    let _ = open_attachment_save_dialog(
        picker.clone(),
        MessageId("m1".into()),
        "part-1".into(),
        "first.pdf".into(),
        "application/pdf".into(),
    );
    let (stale, _) = crate::platform::pending_save_for_test().expect("first request");
    let _ = open_attachment_save_dialog(
        picker.clone(),
        MessageId("m1".into()),
        "part-1".into(),
        "second.pdf".into(),
        "application/pdf".into(),
    );
    let (current, _) = crate::platform::pending_save_for_test().expect("second request");
    assert_ne!(stale, current);

    let task = attachment_save_picked(
        Some(picker.clone()),
        stale,
        Some("content://old".into()),
        None,
    );
    assert_eq!(task.units(), 0, "the superseded result writes nothing");
    let (kept, pending) = crate::platform::pending_save_for_test().expect("kept request");
    assert_eq!(kept, current);
    assert!(
        matches!(pending, crate::platform::PendingSave::Single { filename, .. } if filename == "second.pdf")
    );

    let task = attachment_save_picked(Some(picker), current, Some("content://new".into()), None);
    assert!(task.units() > 0, "the current request's result saves");
    assert!(crate::platform::pending_save_for_test().is_none());
}

#[test]
fn a_picked_target_schedules_the_single_attachment_write() {
    let _guard = DISPATCH_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    crate::platform::clear_pending_save_for_test();
    let picker = picker();
    let _ = open_attachment_save_dialog(
        picker.clone(),
        MessageId("m1".into()),
        "part-1".into(),
        "report.pdf".into(),
        "application/pdf".into(),
    );
    let (request, _) = crate::platform::pending_save_for_test().expect("pending save");

    let task = attachment_save_picked(Some(picker), request, Some("content://picked".into()), None);

    assert!(task.units() > 0, "the write rides a task");
    assert!(crate::platform::pending_save_for_test().is_none());
}

#[test]
fn save_all_picked_schedules_every_attachment_of_the_open_message() {
    let _guard = DISPATCH_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    crate::platform::clear_pending_save_for_test();
    let picker = std::sync::Arc::new(FakePicker::default());
    let task = open_save_all_tree_dialog(picker.clone(), MessageId("m1".into()));
    assert_eq!(task.units(), 0);
    let (request, pending) = crate::platform::pending_save_for_test().expect("pending save");
    assert_eq!(
        pending,
        crate::platform::PendingSave::All {
            message: MessageId("m1".into())
        }
    );
    assert_eq!(picker.calls(), vec![format!("tree {request}")]);

    let mut app = App::for_test();
    app.snapshot.revision = 1;
    app.snapshot.selected_conversation = Some(api::ConversationDetail {
        thread_id: ThreadId("t".into()),
        account_id: AccountId("acc".into()),
        subject: "Quarterly report".into(),
        messages: vec![message_summary(
            "m1",
            vec![AttachmentPart {
                part_id: "part-1".into(),
                filename: "report.pdf".into(),
                content_type: "application/pdf".into(),
                size: 17,
                content_id: None,
                disposition: pige_core::mail::AttachmentDisposition::Attachment,
            }],
        )],
    });
    let open = open_message_attachments(&app.snapshot);

    let task = attachment_save_picked(Some(picker), request, Some("content://tree".into()), open);

    assert!(task.units() > 0, "the batch write rides a task");
    assert!(crate::platform::pending_save_for_test().is_none());
}

#[test]
fn save_all_picked_without_an_open_conversation_writes_nothing() {
    let _guard = DISPATCH_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    crate::platform::clear_pending_save_for_test();
    let picker = picker();
    let _ = open_save_all_tree_dialog(picker.clone(), MessageId("m1".into()));
    let (request, _) = crate::platform::pending_save_for_test().expect("pending save");

    let task = attachment_save_picked(Some(picker), request, Some("content://tree".into()), None);

    assert_eq!(task.units(), 0, "nothing is saved without the parts");
    assert!(crate::platform::pending_save_for_test().is_none());
}

#[test]
fn finished_android_saves_report_like_the_desktop_toasts() {
    let mut app = App::for_test();
    let _ = app.update(Message::AttachmentSavedToUri(Ok("report.pdf".into())));
    assert!(
        app.toast
            .current
            .as_ref()
            .unwrap()
            .1
            .contains("Saved report.pdf.")
    );

    let mut app = App::for_test();
    let _ = app.update(Message::AttachmentsSavedToTree(Ok(2)));
    assert!(
        app.toast
            .current
            .as_ref()
            .unwrap()
            .1
            .contains("Saved 2 files.")
    );

    let mut app = App::for_test();
    let _ = app.update(Message::AttachmentSavedToUri(Err("write failed".into())));
    assert_eq!(app.toast.current.as_ref().unwrap().1, "write failed");
}

#[test]
fn delayed_loading_snapshot_cannot_replace_newer_selection_or_back() {
    let loading = |revision, thread: &str| ModelSnapshot {
        revision,
        selected_conversation: Some(api::ConversationDetail {
            thread_id: ThreadId(thread.into()),
            account_id: AccountId("acc".into()),
            subject: thread.into(),
            messages: vec![api::MessageSummary {
                id: pige_core::mail::MessageId(thread.into()),
                sender: "Ada".into(),
                sender_email: "ada@example.com".into(),
                to: "Me".into(),
                date: 0,
                snippet: String::new(),
                flags: pige_core::mail::Flags::default(),
                has_attachments: false,
                attachments: vec![],
                body: Some(api::MessageBody::Loading),
                signature: pige_core::providers::SignatureStatus::NotApplicable,
            }],
        }),
        ..ModelSnapshot::default()
    };
    let mut app = App::for_test();
    let _ = app.update(Message::Snapshot(loading(2, "B")));
    let _ = app.update(Message::Snapshot(loading(1, "A")));
    assert_eq!(
        app.snapshot
            .selected_conversation
            .as_ref()
            .unwrap()
            .thread_id,
        ThreadId("B".into())
    );
    let _ = app.update(Message::Snapshot(ModelSnapshot {
        revision: 3,
        ..ModelSnapshot::default()
    }));
    let _ = app.update(Message::Snapshot(loading(2, "B")));
    assert!(app.snapshot.selected_conversation.is_none());
}

#[test]
fn a_saved_account_closes_the_dialog_and_schedules_the_first_sync() {
    let mut app = App::for_test();
    app.accounts_open = true;
    app.accounts.start_new();
    let task = app.update(Message::AccountSaved(Ok(AccountSaveResult {
        snapshot: ModelSnapshot::default(),
        warning: None,
        account_id: AccountId("acc".into()),
    })));
    assert!(app.accounts.form.is_none());
    assert!(!app.accounts_open);
    assert!(task.units() > 0, "first sync is scheduled");
}

#[test]
fn a_failed_first_sync_reports_a_toast_and_keeps_the_account() {
    let mut app = App::for_test();
    let before = app.snapshot.clone();
    let _ = app.update(Message::AccountSynced(
        AccountId("acc".into()),
        Err("offline".into()),
    ));
    assert_eq!(app.snapshot, before);
    assert!(
        app.toast
            .current
            .as_ref()
            .unwrap()
            .1
            .contains("First sync failed")
    );
}

#[test]
fn a_rejected_account_keeps_the_dialog_open_for_editing() {
    let mut app = App::for_test();
    app.accounts_open = true;
    app.accounts.start_new();
    let _ = app.update(Message::AccountSaved(Err("bad credentials".into())));
    assert!(app.accounts.form.is_some());
    assert!(app.accounts_open);
}

#[test]
fn list_row_proton_unlock_opens_the_form_before_the_challenge() {
    let mut app = App::for_test();
    app.accounts_open = true;
    let id = AccountId("proton-1".into());
    app.snapshot.accounts = vec![pige_core::api::AccountSummary {
        id: id.clone(),
        label: "Proton".into(),
        email: "alice@proton.me".into(),
        unread: 0,
        color: "#00897b".into(),
        learning_paused: false,
        contact_sources: Vec::new(),
        provider: PROTON_PROVIDER.into(),
        available: true,
        unavailable_reason: None,
    }];

    let _ = app.update(Message::ProtonAuth {
        account: Some(id.clone()),
        email: "alice@proton.me".into(),
        enable_contacts: false,
        resume: true,
    });

    let form = app
        .accounts
        .form
        .as_ref()
        .expect("the list-row reconnect must open the Proton pane");
    assert_eq!(form.method, crate::screens::accounts::AccountMethod::Proton);
    assert_eq!(form.editing, Some(id));
    assert!(form.busy);
}

#[test]
fn successful_sync_applies_snapshot_and_schedules_separate_prefetch() {
    let mut app = App::for_test();
    let snapshot = ModelSnapshot {
        unified_inbox_unread: 7,
        ..ModelSnapshot::default()
    };
    let task = app.update(Message::Synced(Ok(snapshot)));
    assert_eq!(app.snapshot.unified_inbox_unread, 7);
    assert!(
        task.units() > 0,
        "prefetch is scheduled after applying mail"
    );
}

#[test]
fn search_starts_hidden_and_closing_it_clears_the_query() {
    let mut app = App::for_test();
    assert!(!app.search_open);

    let _ = app.update(Message::OpenSearch);
    assert!(app.search_open);

    app.search = "invoice".into();
    let _ = app.update(Message::CloseSearch);
    assert!(!app.search_open);
    assert!(app.search.is_empty());
    assert!(app.search_results.is_empty());
}

#[test]
fn back_closes_search_before_leaving_the_list() {
    let mut app = App::for_test();
    app.search_open = true;
    app.search = "invoice".into();

    let _ = app.update(Message::Back);
    assert!(!app.search_open);
    assert!(app.search.is_empty());
}

#[test]
fn prefetch_toggle_updates_settings() {
    let mut app = App::for_test();
    let _ = app.update(Message::SettingsPrefetchToggled(false));
    assert!(!app.settings.prefetch_bodies);
}

#[test]
fn system_theme_maps_to_dark_light_and_ignores_none() {
    assert_eq!(system_theme_dark(iced::theme::Mode::Dark), Some(true));
    assert_eq!(system_theme_dark(iced::theme::Mode::Light), Some(false));
    // A platform that reports no preference must not override the user's.
    assert_eq!(system_theme_dark(iced::theme::Mode::None), None);
}

#[test]
fn restore_asks_for_confirmation_before_replacing() {
    let mut app = App::for_test();
    app.open_overlay(Overlay::RestorePicker(vec!["a.json".to_string()]));
    let _ = app.update(Message::RestoreChosen("a.json".to_string()));

    assert!(app.restore_picker().is_none(), "the picker closes");
    assert_eq!(
        app.restore_confirm(),
        Some("a.json"),
        "the restore must wait for confirmation"
    );
}

#[test]
fn cancelling_the_restore_confirmation_leaves_that_pending_name_off() {
    let mut app = App::for_test();
    app.open_overlay(Overlay::RestoreConfirm("a.json".to_string()));
    let _ = app.update(Message::RestoreCancelled);
    assert!(app.restore_confirm().is_none());
}

#[test]
fn factory_reset_requires_confirmation() {
    let mut app = App::for_test();
    let _ = app.update(Message::Advanced(
        crate::screens::advanced::Row::FactoryReset,
    ));
    assert!(
        app.is_open(OverlayKind::ResetConfirm),
        "the reset must wait for confirmation"
    );
}

#[test]
fn empty_backup_list_shows_a_toast_not_a_dialog() {
    let mut app = App::for_test();
    let _ = app.update(Message::BackupsListed(Ok(Vec::new())));
    assert!(app.restore_picker().is_none());
    assert_eq!(
        app.toast.current.as_ref().unwrap().1,
        crate::screens::advanced::NO_BACKUPS
    );
}

#[test]
fn restore_success_applies_settings_and_snapshot_and_closes_the_picker() {
    let mut app = App::for_test();
    app.open_overlay(Overlay::RestorePicker(vec!["a.json".to_string()]));
    let outcome = ConfigOutcome {
        snapshot: ModelSnapshot::default(),
        settings: Settings {
            notifications: false,
            ..Settings::default()
        },
        warnings: Vec::new(),
    };
    let _ = app.update(Message::RestoreDone("a.json".to_string(), Ok(outcome)));

    assert!(app.restore_picker().is_none());
    assert!(!app.settings.notifications, "restored settings must apply");
    assert!(app.toast.current.is_some(), "restore reports via toast");
}

#[test]
fn scrolling_reveals_the_scrollbar_then_it_hides_after_the_idle_pause() {
    let idle = || std::time::Instant::now() - crate::app::SCROLLBAR_IDLE;
    let mut app = App::for_test();
    assert!(!app.scrollbars_visible());

    let _ = app.update(Message::Scrolled(120.0));
    assert!(app.scrollbars_visible(), "a real scroll shows the bar");

    // Repeating the same offset is a layout pass, not a scroll.
    app.scroll.last = Some(idle());
    let _ = app.update(Message::Scrolled(120.0));
    assert!(
        !app.scrollbars_visible(),
        "an unchanged offset must not revive the bar"
    );

    // A new offset revives it, and the idle tick clears it again.
    let _ = app.update(Message::Scrolled(240.0));
    assert!(app.scrollbars_visible());
    app.scroll.last = Some(idle());
    let _ = app.update(Message::ScrollTick);
    assert!(!app.scrollbars_visible(), "the idle tick hides the bar");
}

#[test]
fn scrolling_the_inbox_list_moves_the_app_bar_and_shows_the_scrollbar() {
    let now = std::time::Instant::now();
    let mut app = App::for_test();
    app.settings.collapse_app_bar = true;

    let _ = app.update(Message::ListScrolled(40.0));
    assert_eq!(app.list_bar.hidden(now), 40.0, "the bar follows the list");
    assert!(app.scrollbars_visible(), "list scrolling still counts");

    let _ = app.update(Message::ListScrolled(20.0));
    assert!(app.list_bar.animating(), "scrolling back up reveals it");
}

#[test]
fn with_the_setting_off_the_app_bar_stays_put_but_the_scrollbar_still_shows() {
    let now = std::time::Instant::now();
    let mut app = App::for_test();
    app.settings.collapse_app_bar = false;
    let _ = app.update(Message::ListScrolled(80.0));
    assert_eq!(app.list_bar.hidden(now), 0.0);
    assert!(app.scrollbars_visible());
}

#[test]
fn turning_the_setting_off_brings_a_hidden_bar_back() {
    let now = std::time::Instant::now();
    let mut app = App::for_test();
    app.settings.collapse_app_bar = true;
    let _ = app.update(Message::ListScrolled(80.0));
    let _ = app.update(Message::SettingsCollapseBarToggled(false));
    assert!(!app.settings.collapse_app_bar);
    assert_eq!(app.list_bar.hidden(now), 0.0);
}

#[test]
fn scrolling_an_open_message_moves_only_its_own_header_bar() {
    let now = std::time::Instant::now();
    let mut app = App::for_test();
    app.settings.collapse_app_bar = true;

    let _ = app.update(Message::ReaderScrolled(30.0));
    assert_eq!(app.reader_bar.hidden(now), 30.0);
    assert_eq!(app.list_bar.hidden(now), 0.0, "the inbox bar is separate");

    let _ = app.update(Message::ReaderScrolled(10.0));
    assert!(app.reader_bar.animating(), "scrolling up brings it back");
}

#[test]
fn opening_another_message_shows_its_header_bar() {
    let now = std::time::Instant::now();
    let mut app = App::for_test();
    app.settings.collapse_app_bar = true;
    let _ = app.update(Message::ReaderScrolled(200.0));
    let _ = app.update(Message::OpenConversation(ThreadId("t".into())));
    assert_eq!(app.reader_bar.hidden(now), 0.0);
}

#[test]
fn other_scrollers_leave_the_inbox_app_bar_alone() {
    let now = std::time::Instant::now();
    let mut app = App::for_test();
    app.settings.collapse_app_bar = true;
    let _ = app.update(Message::Scrolled(300.0));
    assert_eq!(app.list_bar.hidden(now), 0.0);
}

#[test]
fn back_closes_the_reader_overflow_menu_before_the_conversation() {
    let mut app = App::for_test();
    app.open_overlay(Overlay::ReaderMenu);
    let _ = app.update(Message::Back);
    assert!(!app.is_open(OverlayKind::ReaderMenu));
}

#[test]
fn junk_folder_resolves_the_accounts_spam_folder() {
    use pige_core::api::{AccountSection, FolderSummary};

    let mut app = App::for_test();
    let account = AccountId("acc".into());
    app.snapshot.sections = vec![AccountSection {
        account_id: account.clone(),
        label: "A".into(),
        email: "a@example.com".into(),
        unread: 0,
        capabilities: Default::default(),
        folders: vec![
            FolderSummary {
                id: FolderId("inbox".into()),
                name: "Inbox".into(),
                kind: FolderKind::Inbox,
                unread: 0,
                recent: true,
            },
            FolderSummary {
                id: FolderId("junk".into()),
                name: "Spam".into(),
                kind: FolderKind::Junk,
                unread: 0,
                recent: true,
            },
        ],
    }];
    assert_eq!(app.junk_folder(&account), Some(FolderId("junk".into())));
    assert_eq!(app.junk_folder(&AccountId("other".into())), None);
}

/// A reply prefill as the API would deliver it, with no draft id.
fn reply_seed() -> ComposeSeed {
    ComposeSeed {
        id: None,
        message: pige_core::send::OutgoingMessage {
            account_id: AccountId("acc".into()),
            to: vec![pige_core::mail::Address::new(None, "ada@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Re: Notes".into(),
            body: "A reply body.".into(),
            in_reply_to: Some("<original@example>".into()),
            references: vec!["<original@example>".into()],
        },
        ..Default::default()
    }
}

#[test]
fn reply_from_the_reader_returns_to_the_reader_on_close() {
    let mut app = App::for_test();
    app.snapshot.selected_conversation = Some(api::ConversationDetail {
        thread_id: ThreadId("t".into()),
        account_id: AccountId("acc".into()),
        subject: "Notes".into(),
        messages: vec![message_summary("m1", Vec::new())],
    });

    let _ = app.update(Message::ComposeLoaded(
        ComposeOrigin::Reader,
        Ok(reply_seed()),
    ));
    assert_eq!(
        app.compose_origin,
        Some(ComposeOrigin::Reader),
        "a reply opened from the reader records the reader as its origin"
    );

    // Closing keeps the surface up while the prefill saves as a draft.
    let task = app.update(Message::ComposeClose);
    assert!(app.compose.is_some(), "the save is in flight");
    assert!(
        task.units() > 0,
        "closing a non-empty form schedules a save"
    );

    let _ = app.update(Message::ComposeSaved(Ok(pige_core::send::OutboxId(
        "d1".into(),
    ))));
    assert!(app.compose.is_none());
    assert_eq!(app.compose_origin, None);
    assert!(
        app.snapshot.selected_conversation.is_some(),
        "closing a reply must keep the reader open"
    );
}

/// A saved draft as the API would deliver it, with its outbox id.
fn draft_seed() -> ComposeSeed {
    ComposeSeed {
        id: Some(pige_core::send::OutboxId("d1".into())),
        message: pige_core::send::OutgoingMessage {
            account_id: AccountId("acc".into()),
            to: vec![pige_core::mail::Address::new(None, "ada@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Notes".into(),
            body: String::new(),
            in_reply_to: None,
            references: Vec::new(),
        },
        ..Default::default()
    }
}

#[test]
fn a_draft_opened_from_the_list_returns_to_the_list_on_close() {
    let mut app = App::for_test();

    let _ = app.update(Message::ComposeLoaded(
        ComposeOrigin::List,
        Ok(draft_seed()),
    ));
    assert!(app.compose.is_some());
    assert_eq!(
        app.compose_origin,
        Some(ComposeOrigin::List),
        "a draft opened from the list records the list as its origin"
    );

    // Closing keeps the surface up while the edit saves back to the draft.
    if let Some(compose) = app.compose.as_mut() {
        compose.subject.push_str(" (edited)");
    }
    let task = app.update(Message::ComposeClose);
    assert!(app.compose.is_some(), "the save is in flight");
    assert!(
        task.units() > 0,
        "closing a non-empty form schedules a save"
    );

    let _ = app.update(Message::ComposeSaved(Ok(pige_core::send::OutboxId(
        "d1".into(),
    ))));
    assert!(app.compose.is_none());
    assert_eq!(app.compose_origin, None);
    assert!(
        app.snapshot.selected_conversation.is_none(),
        "closing a draft must return to the list, not the reader"
    );
}

#[test]
fn closing_an_unedited_draft_does_not_save_it_again() {
    let mut app = App::for_test();
    let _ = app.update(Message::ComposeLoaded(
        ComposeOrigin::List,
        Ok(draft_seed()),
    ));
    let task = app.update(Message::ComposeClose);
    assert!(app.compose.is_none(), "an untouched draft just closes");
    assert_eq!(task.units(), 0, "and nothing is saved");
}

#[test]
fn a_new_compose_opens_from_the_list() {
    let mut app = App::for_test();
    app.selected_account = Some(AccountId("acc".into()));

    let _ = app.update(Message::Compose);
    assert!(app.compose.is_some(), "an account exists to compose from");
    assert_eq!(
        app.compose_origin,
        Some(ComposeOrigin::List),
        "new mail opens from the list"
    );
}

#[test]
fn the_compose_back_action_closes_like_close() {
    let mut app = App::for_test();
    app.selected_account = Some(AccountId("acc".into()));
    let _ = app.update(Message::Compose);
    assert!(app.compose.is_some());

    // An empty form closes immediately, exactly like the close action.
    let task = app.update(Message::ComposeBack);
    assert!(app.compose.is_none());
    assert_eq!(app.compose_origin, None);
    assert_eq!(task.units(), 0, "an empty form discards without saving");
}

#[test]
fn closing_a_compose_with_content_auto_saves_it() {
    let mut app = App::for_test();
    app.selected_account = Some(AccountId("acc".into()));
    let _ = app.update(Message::Compose);
    let _ = app.update(Message::ComposeField(
        crate::screens::compose::ComposeField::Subject,
        "Hello".into(),
    ));

    let task = app.update(Message::ComposeClose);
    assert!(
        app.compose.as_ref().is_some_and(|compose| compose.busy),
        "the surface stays open while the draft saves"
    );
    assert!(task.units() > 0, "the save rides a task");

    let _ = app.update(Message::ComposeSaved(Ok(pige_core::send::OutboxId(
        "d1".into(),
    ))));
    assert!(app.compose.is_none());
    assert!(
        app.toast
            .current
            .as_ref()
            .is_some_and(|(_, message)| message == "Draft saved."),
        "the shared toast reports the save"
    );
}

#[test]
fn closing_an_empty_compose_discards_it_immediately() {
    let mut app = App::for_test();
    app.selected_account = Some(AccountId("acc".into()));
    let _ = app.update(Message::Compose);

    let task = app.update(Message::ComposeClose);
    assert!(app.compose.is_none());
    assert_eq!(task.units(), 0, "an empty form discards without saving");
}

#[test]
fn save_all_collects_every_attachment_descriptor_of_the_open_message() {
    let part = |part_id: &str, filename: &str| pige_core::mail::AttachmentPart {
        part_id: part_id.into(),
        filename: filename.into(),
        content_type: "application/pdf".into(),
        size: 3,
        content_id: None,
        disposition: pige_core::mail::AttachmentDisposition::Attachment,
    };
    let snapshot = ModelSnapshot {
        selected_conversation: Some(api::ConversationDetail {
            thread_id: ThreadId("t".into()),
            account_id: AccountId("acc".into()),
            subject: "s".into(),
            messages: vec![api::MessageSummary {
                id: pige_core::mail::MessageId("m".into()),
                sender: "Ada".into(),
                sender_email: "ada@example.com".into(),
                to: "Me".into(),
                date: 0,
                snippet: String::new(),
                flags: pige_core::mail::Flags::default(),
                has_attachments: true,
                attachments: vec![part("1", "a.pdf"), part("2", "b.pdf")],
                body: None,
                signature: pige_core::providers::SignatureStatus::NotApplicable,
            }],
        }),
        ..ModelSnapshot::default()
    };

    let (message, parts) =
        open_message_attachments(&snapshot).expect("the open message's descriptors");
    assert_eq!(message, pige_core::mail::MessageId("m".into()));
    assert_eq!(parts, vec![part("1", "a.pdf"), part("2", "b.pdf")]);

    // No open conversation: Save all has nothing to act on.
    assert!(open_message_attachments(&ModelSnapshot::default()).is_none());
}

/// The api is process-global; api tests take this lock so parallel tests
/// cannot supersede each other's initialization.
static API_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[test]
fn the_divider_drag_clamps_to_keep_both_panes_usable() {
    let mut app = App::for_test();
    app.size = iced::Size::new(900.0, 500.0);
    app.compose = Some(ComposeState::new(AccountId("acc".into())));
    // The first move seeds the anchor; the next applies its delta.
    let _ = app.update(Message::ComposeDividerGrabbed);
    let _ = app.update(Message::ComposeDividerDragged { y: 250.0 });
    // Drag far past the bottom (y grows downward): the composer shrinks
    // to its minimum, the reader takes the rest.
    let _ = app.update(Message::ComposeDividerDragged { y: 10_000.0 });
    let pane = app.reader_pane_height();
    assert!((app.dock.split * pane - COMPOSER_MIN_HEIGHT).abs() < 0.5);
    // Drag far past the top: the reader keeps its minimum, the composer
    // takes the rest.
    let _ = app.update(Message::ComposeDividerDragged { y: -10_000.0 });
    assert!((app.dock.split * pane - (pane - READER_MIN_HEIGHT)).abs() < 0.5);
    // Still grabbed: the move is clamped back to the composer minimum
    // (the genuine hover-inertness pin is the released pair below).
    let _ = app.update(Message::ComposeDividerDragged { y: 5.0 });
    assert!((app.dock.split * pane - COMPOSER_MIN_HEIGHT).abs() < 0.5);
    // A grab without a move, then release: later events are inert.
    let _ = app.update(Message::ComposeDividerGrabbed);
    let _ = app.update(Message::ComposeDividerReleased);
    let before = app.dock.split;
    let _ = app.update(Message::ComposeDividerDragged { y: 5.0 });
    assert_eq!(
        app.dock.split, before,
        "dragging while released does nothing"
    );
    // A pane too short for both minima (200 < 160 + 120): the composer's
    // minimum wins, and the clamp never divides by zero or panics.
    let mut tiny = App::for_test();
    tiny.size = iced::Size::new(900.0, 200.0);
    tiny.compose = Some(ComposeState::new(AccountId("acc".into())));
    let _ = tiny.update(Message::ComposeDividerGrabbed);
    let _ = tiny.update(Message::ComposeDividerDragged { y: 100.0 });
    let _ = tiny.update(Message::ComposeDividerDragged { y: 190.0 });
    let pane = tiny.reader_pane_height();
    assert!((tiny.dock.split * pane - COMPOSER_MIN_HEIGHT).abs() < 0.5);
}

#[test]
fn a_new_or_reopened_compose_starts_expanded() {
    let mut app = App::for_test();
    app.compose = Some(ComposeState::new(AccountId("acc".into())));
    let _ = app.update(Message::ComposeCollapseToggled);
    assert!(app.dock.collapsed);
    // An empty form closes immediately (a non-empty one waits for its
    // save); Back exercises the close path either way.
    let compose = app.compose.as_mut().unwrap();
    compose.to.clear();
    compose.cc.clear();
    compose.bcc.clear();
    compose.subject.clear();
    compose.body = iced::widget::text_editor::Content::new();
    let _ = app.update(Message::ComposeBack);
    assert!(app.compose.is_none());
    let _ = app.update(Message::ComposeLoaded(
        ComposeOrigin::List,
        Ok(ComposeSeed {
            id: None,
            message: draft_message(AccountId("acc".into())),
            ..Default::default()
        }),
    ));
    assert!(app.compose.is_some());
    assert!(!app.dock.collapsed, "a fresh compose starts expanded");
}

/// A conversation snapshot the docked-flow tests can select.
fn docked_conversation() -> pige_core::api::ConversationDetail {
    use pige_core::api::ConversationDetail;
    use pige_core::mail::ThreadId;
    ConversationDetail {
        thread_id: ThreadId("t".into()),
        account_id: AccountId("acc".into()),
        subject: "s".into(),
        messages: Vec::new(),
    }
}

#[test]
fn a_dismissed_drag_does_not_leak_into_the_next_compose() {
    let mut app = App::for_test();
    app.compose = Some(ComposeState::new(AccountId("acc".into())));
    let _ = app.update(Message::ComposeDividerGrabbed);
    let _ = app.update(Message::ComposeDividerDragged { y: 250.0 });
    // Dismiss mid-drag: an empty form closes immediately.
    let _ = app.update(Message::ComposeBack);
    assert!(app.compose.is_none());
    let _ = app.update(Message::ComposeLoaded(
        ComposeOrigin::List,
        Ok(ComposeSeed {
            id: None,
            message: draft_message(AccountId("acc".into())),
            ..Default::default()
        }),
    ));
    assert!(
        !app.dock.dragging,
        "a stuck drag must not survive dismissal"
    );
    // Plain mouse movement over the column (no grab) never resizes.
    let split = app.dock.split;
    let _ = app.update(Message::ComposeDividerDragged { y: 300.0 });
    let _ = app.update(Message::ComposeDividerDragged { y: 350.0 });
    assert_eq!(app.dock.split, split, "hover without a grab is inert");
}

#[test]
fn a_new_compose_from_the_app_bar_starts_expanded() {
    let mut app = App::for_test();
    app.selected_account = Some(AccountId("acc".into()));
    let _ = app.update(Message::Compose);
    let _ = app.update(Message::ComposeCollapseToggled);
    assert!(app.dock.collapsed);
    // Compose again from the app bar: a fresh draft must not hide in a
    // collapsed bar.
    let _ = app.update(Message::Compose);
    assert!(app.compose.is_some());
    assert!(
        !app.dock.collapsed,
        "the replaced compose's collapsed state is not inherited"
    );
}

#[test]
fn sending_while_docked_keeps_the_reader_open() {
    let mut app = App::for_test();
    app.snapshot.selected_conversation = Some(docked_conversation());
    app.compose = Some(ComposeState::new(AccountId("acc".into())));
    assert!(app.compose_is_docked(Breakpoint::Expanded));

    // The send result carries the API's snapshot, which still names the
    // open conversation (sending never touches the selection): the
    // reader above must survive the composer's dismissal.
    let outcome = pige_core::api::SendOutcome {
        snapshot: app.snapshot.clone(),
        queued: false,
    };
    let _ = app.update(Message::ComposeSent(Ok(outcome)));

    assert!(app.compose.is_none(), "the composer is dismissed");
    assert!(
        app.snapshot.selected_conversation.is_some(),
        "the reader above stays open"
    );
    assert!(
        !app.compose_is_docked(Breakpoint::Expanded),
        "no composer, no dock"
    );
}

#[tokio::test]
async fn reader_back_while_docked_returns_to_a_full_pane_composer() {
    let _guard = API_LOCK.lock().await;
    let _harness = ApiHarness::new();
    let mut app = App::for_test();
    app.snapshot.unified_selected = true;
    app.snapshot.selected_conversation = Some(docked_conversation());
    app.compose = Some(ComposeState::new(AccountId("acc".into())));
    assert!(app.compose_is_docked(Breakpoint::Expanded));

    let task = app.update(Message::ConversationBack);
    drive(&mut app, task).await;

    assert!(
        app.snapshot.selected_conversation.is_none(),
        "the reader closed"
    );
    assert!(
        app.compose.is_some(),
        "the draft survives the reader closing"
    );
    assert!(
        !app.compose_is_docked(Breakpoint::Expanded),
        "without a conversation the composer is a full pane again"
    );
}

#[tokio::test]
async fn back_while_docked_closes_with_autosave() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let account = harness.add_account().await;
    let mut app = App::for_test();
    app.snapshot.selected_conversation = Some(docked_conversation());
    let _ = app.update(Message::ComposeLoaded(
        ComposeOrigin::Reader,
        Ok(ComposeSeed {
            id: None,
            message: draft_message(account),
            ..Default::default()
        }),
    ));
    assert!(app.compose_is_docked(Breakpoint::Expanded));

    // Back from the docked composer goes through the same close path:
    // the typed text is saved, the reader above stays.
    let task = app.update(Message::Back);
    drive(&mut app, task).await;

    assert!(app.compose.is_none());
    assert!(
        app.snapshot.selected_conversation.is_some(),
        "Back closed the composer, not the reader"
    );
    assert!(
        !api::list_drafts().unwrap().is_empty(),
        "the typed text was auto-saved as a draft"
    );
}

/// Run a task exactly as the iced runtime would, feeding every output
/// message back through `update`.
async fn drive(app: &mut App, task: Task<Message>) {
    use futures::StreamExt;
    use iced_runtime::task::into_stream;
    let Some(stream) = into_stream(task) else {
        return;
    };
    futures::pin_mut!(stream);
    while let Some(action) = stream.next().await {
        if let iced_runtime::Action::Output(message) = action {
            let _ = app.update(message);
        }
    }
}

/// An initialized api against fake transports, mirroring the harness the
/// `pige_core` outbox tests use.
struct ApiHarness {
    dir: tempfile::TempDir,
}

impl ApiHarness {
    fn new() -> Self {
        use pige_core::platform::fake::{
            FakeBackupStore, FakeCredentials, FakeNotifier, FakeOpener, FakeTransportFactory,
        };
        let dir = tempfile::TempDir::new().unwrap();
        let credentials = std::sync::Arc::new(FakeCredentials::default());
        let factory = std::sync::Arc::new(FakeTransportFactory::default());
        api::reset_for_tests();
        api::init(api::Config {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
            config_dir: dir.path().join("config"),
            providers: std::sync::Arc::new(pige_core::providers::imap::imap_registry(
                factory.clone(),
                credentials.clone(),
            )),
            credentials,
            notifier: std::sync::Arc::new(FakeNotifier::default()),
            opener: std::sync::Arc::new(FakeOpener::default()),
            transport: factory.clone(),
            backups: std::sync::Arc::new(FakeBackupStore::new()),
            auth: None,
        })
        .unwrap();
        Self { dir }
    }

    async fn add_account(&self) -> pige_core::account::AccountId {
        let snapshot = api::add_account(AccountInput {
            label: "Personal".to_string(),
            email: "ada@example.com".to_string(),
            display_name: "Ada Lovelace".to_string(),
            username: "ada@example.com".to_string(),
            password: "secret".to_string(),
            imap: pige_core::ServerConfig {
                host: "imap.example.com".to_string(),
                port: 993,
                security: pige_core::Security::Tls,
            },
            smtp: pige_core::ServerConfig {
                host: "smtp.example.com".to_string(),
                port: 465,
                security: pige_core::Security::Tls,
            },
        })
        .await
        .unwrap();
        snapshot.accounts[0].id.clone()
    }
}

fn draft_message(account: pige_core::account::AccountId) -> pige_core::send::OutgoingMessage {
    pige_core::send::OutgoingMessage {
        account_id: account,
        to: vec![pige_core::mail::Address::new(None, "charles@example.com")],
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: "A saved draft".to_string(),
        body: "Body of the draft.".to_string(),
        in_reply_to: None,
        references: Vec::new(),
    }
}

/// Open a composer from a prefill carrying `body`, addressed to one person.
fn app_composing(body: &str) -> App {
    let mut app = App::for_test();
    let mut message = draft_message(AccountId("acc".into()));
    message.body = body.to_string();
    let _ = app.update(Message::ComposeLoaded(
        ComposeOrigin::List,
        Ok(ComposeSeed {
            message,
            ..Default::default()
        }),
    ));
    assert!(app.compose.is_some());
    app
}

fn file(name: &str) -> pige_core::providers::SubmissionAttachment {
    api::outgoing_attachment(name, b"bytes".to_vec())
}

#[test]
fn picked_files_show_up_in_the_composer_and_can_be_removed() {
    let mut app = app_composing("Hello");
    let _ = app.update(Message::ComposeAttachmentsRead(vec![
        Ok(file("a.pdf")),
        Err("Could not read b.pdf: missing".to_string()),
    ]));
    let compose = app.compose.as_ref().unwrap();
    assert_eq!(compose.attachments.len(), 1);
    assert!(compose.notice.as_deref().unwrap().contains("b.pdf"));
    // The chips and the attach button render.
    let _ = app.view(window::Id::unique());

    let id = app.compose.as_ref().unwrap().attachments[0].id.clone();
    let _ = app.update(Message::ComposeRemoveAttachment(id));
    assert!(app.compose.as_ref().unwrap().attachments.is_empty());
}

#[test]
fn save_all_acts_on_the_message_whose_button_was_pressed() {
    let part = |id: &str, name: &str| AttachmentPart {
        part_id: id.into(),
        filename: name.into(),
        content_type: "application/pdf".into(),
        size: 1,
        content_id: None,
        disposition: pige_core::mail::AttachmentDisposition::Attachment,
    };
    let snapshot = ModelSnapshot {
        selected_conversation: Some(api::ConversationDetail {
            thread_id: ThreadId("t".into()),
            account_id: AccountId("acc".into()),
            subject: "s".into(),
            messages: vec![
                message_summary("new", vec![part("1", "new.pdf")]),
                message_summary("old", vec![part("1", "old-a.pdf"), part("2", "old-b.pdf")]),
                message_summary("none", Vec::new()),
            ],
        }),
        ..ModelSnapshot::default()
    };
    let old = message_attachments(&snapshot, &MessageId("old".into())).unwrap();
    assert_eq!(old.len(), 2, "an earlier message saves its own files");
    assert_eq!(old[0].filename, "old-a.pdf");
    assert!(message_attachments(&snapshot, &MessageId("none".into())).is_none());
    assert!(message_attachments(&snapshot, &MessageId("gone".into())).is_none());
}

#[test]
fn a_picture_preview_opens_and_back_closes_it_first() {
    let mut app = App::for_test();
    let preview = crate::app::AttachmentPreview {
        message: MessageId("m".into()),
        part: "1".into(),
        filename: "photo.png".into(),
        handle: iced::widget::image::Handle::from_bytes(vec![0u8; 4]),
    };
    let _ = app.update(Message::AttachmentPreviewReady(Ok(preview)));
    assert!(app.attachment_preview().is_some());
    let _ = app.view(window::Id::unique());

    let _ = app.update(Message::Back);
    assert!(
        app.attachment_preview().is_none(),
        "Back closes the preview"
    );
}

#[test]
fn files_dropped_with_no_composer_open_are_ignored() {
    let mut app = App::for_test();
    let _ = app.update(Message::ComposeFilesPicked(vec!["/tmp/x.txt".into()]));
    assert!(app.compose.is_none());
}

#[test]
fn send_pauses_once_when_the_text_promises_a_missing_attachment() {
    let mut app = app_composing("Please see the attached invoice.");
    let _ = app.update(Message::ComposeSend);
    let compose = app.compose.as_ref().unwrap();
    assert!(!compose.busy, "the first Send only warns");
    assert!(
        compose
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("no file is attached"))
    );

    let _ = app.update(Message::ComposeSend);
    assert!(
        app.compose.as_ref().unwrap().busy,
        "pressing Send again sends as written"
    );
}

#[test]
fn send_does_not_pause_when_a_file_is_attached() {
    let mut app = app_composing("Please see the attached invoice.");
    let _ = app.update(Message::ComposeAttachmentsRead(vec![Ok(file(
        "invoice.pdf",
    ))]));
    let _ = app.update(Message::ComposeSend);
    assert!(app.compose.as_ref().unwrap().busy);
}

#[test]
fn a_forward_seed_arrives_with_its_files_and_any_warning() {
    let mut app = App::for_test();
    let _ = app.update(Message::ComposeLoaded(
        ComposeOrigin::Reader,
        Ok(ComposeSeed {
            message: draft_message(AccountId("acc".into())),
            attachments: vec![file("orig.pdf")],
            notice: Some("one file could not be added".to_string()),
            ..Default::default()
        }),
    ));
    let compose = app.compose.as_ref().unwrap();
    assert_eq!(compose.attachments[0].filename, "orig.pdf");
    assert!(compose.notice.is_some());
    assert!(
        !compose.is_unchanged_draft(),
        "a forward is not a saved draft"
    );
}

#[tokio::test]
async fn sending_a_draft_from_the_composer_sends_the_draft_row_in_place() {
    let _guard = API_LOCK.lock().await;
    let harness = ApiHarness::new();
    let account = harness.add_account().await;
    let draft_id = api::save_draft(draft_message(account.clone()), Vec::new()).unwrap();

    let mut app = App::for_test();
    let entry = api::draft(&draft_id).unwrap().expect("the saved draft");
    let _ = app.update(Message::ComposeLoaded(
        ComposeOrigin::List,
        Ok(ComposeSeed {
            id: Some(entry.id),
            message: entry.message,
            ..Default::default()
        }),
    ));
    assert!(app.compose.is_some());

    // Send from the open composer and run the task the runtime would run.
    let task = app.update(Message::ComposeSend);
    drive(&mut app, task).await;

    // The draft row itself became the submission: it left the Drafts
    // list, and no second row was created for the same message.
    assert!(
        api::list_drafts().unwrap().is_empty(),
        "sending a draft must send the draft row in place, not leave it behind"
    );
    let store =
        pige_core::Store::open(harness.dir.path().join("data").join(api::DB_FILE_NAME)).unwrap();
    store.migrate().unwrap();
    let entry = store
        .outbox_entry(&draft_id)
        .unwrap()
        .expect("the draft row survives as the submission");
    assert_ne!(
        entry.state,
        pige_core::send::SubmissionState::Draft,
        "the row must have left the draft state: {:?}",
        entry.state
    );
    assert!(app.compose.is_none(), "the composer closes after the send");
}

#[test]
fn the_eye_button_toggles_password_visibility_per_form() {
    let mut app = App::for_test();
    // No form open: nothing to toggle, and it must not panic.
    let _ = app.update(Message::TogglePasswordVisible);

    app.accounts.form = Some(crate::screens::accounts::AccountForm::new());
    assert!(!app.accounts.form.as_ref().unwrap().show_password);
    let _ = app.update(Message::TogglePasswordVisible);
    assert!(app.accounts.form.as_ref().unwrap().show_password);
    let _ = app.update(Message::TogglePasswordVisible);
    assert!(!app.accounts.form.as_ref().unwrap().show_password);

    // A freshly opened form always starts masked.
    let _ = app.update(Message::TogglePasswordVisible);
    app.accounts.form = Some(crate::screens::accounts::AccountForm::new());
    assert!(!app.accounts.form.as_ref().unwrap().show_password);
}

#[test]
fn a_new_account_form_opens_on_imap_even_when_native_providers_exist() {
    use crate::screens::accounts::AccountMethod;
    let mut app = App::for_test();
    app.accounts.start_new_with_providers(true, true);
    assert_eq!(
        app.accounts.form.as_ref().map(|form| form.method),
        Some(AccountMethod::Imap)
    );
}

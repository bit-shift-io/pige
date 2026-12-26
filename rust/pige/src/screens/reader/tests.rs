use super::*;

fn with_body(body: Option<MessageBody>) -> MessageSummary {
    MessageSummary {
        id: pige_core::MessageId("message".into()),
        sender: "Ada".into(),
        sender_email: "ada@example.com".into(),
        to: "me".into(),
        date: 0,
        snippet: String::new(),
        flags: pige_core::mail::Flags::default(),
        has_attachments: false,
        attachments: Vec::new(),
        body,
        signature: SignatureStatus::NotApplicable,
    }
}

#[test]
fn the_toolbar_shows_what_fits_and_overflows_the_rest() {
    // touch target 48, x.s 4: reserved 104, per action 52.
    assert_eq!(fit_action_count(5, 600.0), 5);
    assert_eq!(fit_action_count(5, 300.0), 3);
    assert_eq!(fit_action_count(5, 200.0), 1);
    assert_eq!(fit_action_count(5, 100.0), 0);
    assert_eq!(fit_action_count(0, 600.0), 0);
    assert_eq!(fit_action_count(5, f32::NAN), 0);
}

fn menu_app(junk: bool, current: &str, sender_email: &str) -> App {
    use pige_core::account::AccountId;
    use pige_core::api::{AccountSection, ConversationDetail, FolderSummary};
    use pige_core::mail::{FolderId, MessageId, ThreadId};

    let mut app = App::for_test();
    let account = AccountId("acc".into());
    let folder = |id: &str, name: &str, kind: FolderKind| FolderSummary {
        id: FolderId(id.into()),
        name: name.into(),
        kind,
        unread: 0,
        recent: true,
    };
    let mut folders = vec![
        folder("inbox", "Inbox", FolderKind::Inbox),
        folder("sent", "Sent", FolderKind::Sent),
    ];
    if junk {
        folders.push(folder("junk", "Spam", FolderKind::Junk));
    }
    app.snapshot.sections = vec![AccountSection {
        account_id: account.clone(),
        label: "A".into(),
        email: "a@example.com".into(),
        unread: 0,
        capabilities: Default::default(),
        folders,
    }];
    app.snapshot.selected_folder = Some(FolderId(current.into()));
    app.snapshot.selected_conversation = Some(ConversationDetail {
        thread_id: ThreadId("t".into()),
        account_id: account,
        subject: "s".into(),
        messages: vec![MessageSummary {
            id: MessageId("m".into()),
            sender: "Bob".into(),
            sender_email: sender_email.into(),
            to: "me".into(),
            date: 0,
            snippet: String::new(),
            flags: pige_core::mail::Flags::default(),
            has_attachments: false,
            attachments: Vec::new(),
            body: None,
            signature: SignatureStatus::NotApplicable,
        }],
    });
    app
}

fn extra_labels(app: &App) -> Vec<&'static str> {
    menu_extras(app)
        .into_iter()
        .map(|action| action.label)
        .collect()
}

#[test]
fn overflow_menu_follows_the_folder_and_sender_context() {
    assert_eq!(
        extra_labels(&menu_app(true, "inbox", "bob@example.com")),
        vec!["Move to", "Report spam", "Block sender", "Print"]
    );
    // No spam folder: no Report spam.
    assert_eq!(
        extra_labels(&menu_app(false, "inbox", "bob@example.com")),
        vec!["Move to", "Block sender", "Print"]
    );
    // Already in Spam: Report spam hidden.
    assert_eq!(
        extra_labels(&menu_app(true, "junk", "bob@example.com")),
        vec!["Move to", "Block sender", "Print"]
    );
    // No sender address: Block hidden.
    assert_eq!(
        extra_labels(&menu_app(true, "inbox", "")),
        vec!["Move to", "Report spam", "Print"]
    );
}

#[test]
fn reader_pane_and_menu_build_for_an_open_conversation() {
    let app = menu_app(true, "inbox", "bob@example.com");
    // Both a comfortable and a cramped pane must build; the cramped one
    // pushes the primary actions into the overflow.
    for width in [600.0, 150.0] {
        let _ = reader_pane(&app, width);
        let _ = reader_menu(&app, width);
    }
}

#[test]
fn attachment_section_builds_with_the_save_actions() {
    let part = |part_id: &str, filename: &str| pige_core::mail::AttachmentPart {
        part_id: part_id.into(),
        filename: filename.into(),
        content_type: "application/pdf".into(),
        size: 3,
        content_id: None,
        disposition: pige_core::mail::AttachmentDisposition::Attachment,
    };
    let mut app = menu_app(true, "inbox", "bob@example.com");
    let detail = app.snapshot.selected_conversation.as_mut().unwrap();
    detail.messages[0].has_attachments = true;
    detail.messages[0].attachments = vec![part("1", "a.pdf"), part("2", "b.pdf")];

    // A comfortable and a cramped pane must both build the chips and the
    // Save all control.
    for width in [600.0, 150.0] {
        let _ = reader_pane(&app, width);
    }
}

#[test]
fn invalid_signature_status_is_visible() {
    use pige_core::providers::SignatureStatus;

    let badge = signature_badge(SignatureStatus::Invalid).expect("an invalid signature is shown");
    assert!(
        badge.label().to_ascii_lowercase().contains("invalid"),
        "the reader must name the invalid signature: {}",
        badge.label()
    );
    assert!(badge.is_error());
    assert!(
        signature_badge(SignatureStatus::NotApplicable).is_none(),
        "ordinary mail has no signature badge"
    );
    assert!(signature_badge(SignatureStatus::Verified).is_some());
    assert!(signature_badge(SignatureStatus::Unverified).is_some());
    assert!(signature_badge(SignatureStatus::Unsupported).is_some());
}

#[test]
fn body_kind_distinguishes_loading_from_missing() {
    assert_eq!(
        reader_body_kind(&with_body(Some(MessageBody::Loading))),
        ReaderBody::Loading
    );
    assert_eq!(reader_body_kind(&with_body(None)), ReaderBody::Missing);
    assert_eq!(
        reader_body_kind(&with_body(Some(MessageBody::TooLarge))),
        ReaderBody::TooLarge
    );
    assert_eq!(
        reader_body_kind(&with_body(Some(MessageBody::Failed(
            "the body failed its integrity check".to_string()
        )))),
        ReaderBody::Failed
    );
}

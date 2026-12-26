use super::*;
use iced::widget::text_editor;
use pige_core::account::AccountId;
use pige_core::api::{DeliveryPreviewError, RecipientSuggestion};
use pige_core::mail::Address;
use pige_core::providers::SubmissionAttachment;
use pige_core::send::{OutboxId, OutgoingMessage};

#[test]
fn only_pictures_get_a_thumbnail_and_removing_one_drops_it() {
    let mut compose = compose();
    compose.add_attachments(vec![Ok(part("photo.png", 16)), Ok(part("notes.pdf", 16))]);
    assert_eq!(compose.previews.len(), 1);
    let photo = compose.attachments[0].id.clone();
    assert!(compose.previews.contains_key(&photo));
    compose.remove_attachment(&photo);
    assert!(compose.previews.is_empty());
}

fn part(name: &str, size: usize) -> SubmissionAttachment {
    pige_core::api::outgoing_attachment(name, vec![0u8; size])
}

fn compose() -> ComposeState {
    ComposeState::new(pige_core::account::AccountId("acc".into()))
}

#[test]
fn picked_files_attach_in_order_and_can_be_removed() {
    let mut compose = compose();
    compose.add_attachments(vec![Ok(part("a.txt", 10)), Ok(part("b.txt", 20))]);
    assert_eq!(compose.attachments.len(), 2);
    assert_eq!(compose.attachment_bytes(), 30);
    assert!(!compose.is_empty(), "an attachment alone is worth saving");

    let first = compose.attachments[0].id.clone();
    compose.remove_attachment(&first);
    assert_eq!(compose.attachments.len(), 1);
    assert_eq!(compose.attachments[0].filename, "b.txt");
}

#[test]
fn an_unreadable_file_is_reported_and_the_rest_still_attach() {
    let mut compose = compose();
    compose.add_attachments(vec![
        Err("Could not read gone.txt: not found".to_string()),
        Ok(part("ok.txt", 5)),
    ]);
    assert_eq!(compose.attachments.len(), 1);
    let notice = compose.notice.as_deref().unwrap();
    assert!(notice.contains("gone.txt"), "{notice}");
}

#[test]
fn files_past_the_total_cap_are_refused_by_name() {
    let mut compose = compose();
    let mib = 1024 * 1024;
    compose.add_attachments(vec![Ok(part("one.bin", 20 * mib))]);
    compose.add_attachments(vec![Ok(part("two.bin", 10 * mib))]);
    assert_eq!(
        compose.attachments.len(),
        1,
        "the second would exceed 25 MB"
    );
    assert!(compose.notice.as_deref().unwrap().contains("two.bin"));
}

#[test]
fn a_size_warning_shows_only_near_the_provider_limit() {
    let mut compose = compose();
    let mib = 1024 * 1024;
    compose.add_attachments(vec![Ok(part("small.bin", 5 * mib))]);
    assert!(compose.attachment_size_warning().is_none());
    compose.add_attachments(vec![Ok(part("big.bin", 15 * mib))]);
    let warning = compose.attachment_size_warning().expect("20 MB is close");
    assert!(warning.contains("25 MB"), "{warning}");
}

#[test]
fn a_promised_attachment_that_is_missing_is_noticed() {
    let mut compose = compose();
    compose.body = text_editor::Content::with_text("Hi, please find the report attached.");
    assert!(compose.forgot_attachment());

    compose.add_attachments(vec![Ok(part("report.pdf", 4))]);
    assert!(
        !compose.forgot_attachment(),
        "with a file there is nothing to warn about"
    );

    let mut plain = self::compose();
    plain.body = text_editor::Content::with_text("Lunch on Friday?");
    assert!(!plain.forgot_attachment());
}

#[test]
fn quoted_text_never_counts_as_promising_an_attachment() {
    let mut compose = compose();
    compose.body =
        text_editor::Content::with_text("Sounds good.\n\n> I attached the file yesterday.");
    assert!(!compose.forgot_attachment());
    compose.subject = "Re: the attachment".to_string();
    assert!(
        compose.forgot_attachment(),
        "the subject is the user's own text"
    );
}

#[test]
fn a_reopened_draft_with_files_is_unchanged_until_a_file_changes() {
    let message = OutgoingMessage {
        account_id: pige_core::account::AccountId("acc".into()),
        to: vec![pige_core::mail::Address::new(
            None,
            "a@example.com".to_string(),
        )],
        subject: "Hello".into(),
        ..Default::default()
    };
    let mut compose = ComposeState::from_message(message, Some(OutboxId("d1".into())))
        .with_attachments(vec![part("a.txt", 3)]);
    assert!(compose.is_unchanged_draft());
    let id = compose.attachments[0].id.clone();
    compose.remove_attachment(&id);
    assert!(!compose.is_unchanged_draft(), "removing a file is an edit");
}

use pige_core::api::SuggestionSource;

#[test]
fn cc_bcc_hide_until_asked_or_filled() {
    let mut compose = ComposeState::new(pige_core::account::AccountId("acc".into()));
    assert!(!compose.shows_cc_bcc());
    compose.cc = "a@example.com".into();
    assert!(compose.shows_cc_bcc(), "a filled Cc must stay visible");
    compose.cc.clear();
    compose.show_cc_bcc = true;
    assert!(compose.shows_cc_bcc());
}

#[test]
fn reopened_draft_counts_as_unchanged_until_edited() {
    let message = OutgoingMessage {
        account_id: pige_core::account::AccountId("acc".into()),
        to: vec![pige_core::mail::Address::new(
            None,
            "a@example.com".to_string(),
        )],
        subject: "Hello".into(),
        body: "Hi there".into(),
        ..Default::default()
    };
    let mut compose = ComposeState::from_message(message.clone(), Some(OutboxId("d1".into())));
    assert!(compose.is_unchanged_draft());
    compose.subject.push('!');
    assert!(!compose.is_unchanged_draft());

    // A reply or forward being started is not a saved draft.
    assert!(!ComposeState::from_message(message, None).is_unchanged_draft());
}

#[test]
fn compose_screen_builds_for_the_pane_and_the_full_screen() {
    let app = crate::app::App::for_test();
    let compose = ComposeState::new(pige_core::account::AccountId("acc".into()));

    // The same surface renders full-screen on compact and in the reader
    // pane slot on wider windows; both must build.
    let _ = screen(&app, &compose);
}

#[test]
fn the_collapsed_bar_names_the_draft_by_its_subject() {
    let mut compose = ComposeState::new(pige_core::account::AccountId("acc".into()));
    // No subject yet: the category title stands in.
    assert_eq!(collapsed_title(&compose), "New message");
    compose.subject = "  Q3 report notes  ".to_string();
    assert_eq!(collapsed_title(&compose), "Q3 report notes");
    // A reply with a subject is named by the subject, not "Reply".
    compose.in_reply_to = Some("<parent@example.com>".to_string());
    assert_eq!(collapsed_title(&compose), "Q3 report notes");
}

#[test]
fn docked_screen_builds_collapsed_and_expanded() {
    let mut app = crate::app::App::for_test();
    app.size = iced::Size::new(1300.0, 800.0);
    let compose = ComposeState::new(pige_core::account::AccountId("acc".into()));

    // Expanded: the split shares the pane; collapsed: a slim bar.
    let _ = docked_screen(&app, &compose);
    app.dock.collapsed = true;
    let _ = docked_screen(&app, &compose);

    // A pane too short for both minima: the clamp degrades gracefully.
    app.size = iced::Size::new(1300.0, 200.0);
    app.dock.collapsed = false;
    let _ = docked_screen(&app, &compose);
}

#[test]
fn external_ordinary_warning_is_not_encryption_badge() {
    use pige_core::api::DeliveryClass;
    use pige_core::mail::Address;

    let preview = pige_core::api::DeliveryPreview {
        recipients: vec![
            pige_core::api::DeliveryClassification {
                address: Address::new(None, "friend@example.com"),
                class: DeliveryClass::ExternalOrdinary,
            },
            pige_core::api::DeliveryClassification {
                address: Address::new(None, "colleague@proton.me"),
                class: DeliveryClass::EndToEndEncrypted,
            },
        ],
    };
    let state = DeliveryState::Ready(preview);
    let notice = delivery_notice(&state).expect("a mixed classification is shown");
    assert!(
        !notice.encrypted,
        "an ordinary external recipient must never get an encryption badge"
    );
    assert!(
        notice.message.to_ascii_lowercase().contains("not")
            && notice.message.to_ascii_lowercase().contains("encrypt"),
        "the warning must say the ordinary copy is not encrypted: {}",
        notice.message
    );
    assert!(
        notice.message.contains("friend@example.com"),
        "the warning names the ordinary recipient: {}",
        notice.message
    );

    let encrypted = DeliveryState::Ready(pige_core::api::DeliveryPreview {
        recipients: vec![pige_core::api::DeliveryClassification {
            address: Address::new(None, "colleague@proton.me"),
            class: DeliveryClass::EndToEndEncrypted,
        }],
    });
    let notice = delivery_notice(&encrypted).expect("encrypted classification");
    assert!(notice.encrypted);
    assert!(
        !notice
            .message
            .to_ascii_lowercase()
            .contains("not encrypted")
    );
}

#[test]
fn transient_delivery_failure_does_not_block_send() {
    let mut compose = ComposeState::new(AccountId("a".into()));
    assert!(compose.apply_delivery(
        0,
        Err(DeliveryPreviewError::transient("could not reach Proton"))
    ));
    assert_eq!(compose.delivery, DeliveryState::Unknown);
    assert!(
        compose.blocked_delivery().is_none(),
        "an offline/transient key lookup is not a policy refusal"
    );
}

#[test]
fn policy_delivery_failure_blocks_send() {
    let mut compose = ComposeState::new(AccountId("a".into()));
    assert!(compose.apply_delivery(
        0,
        Err(DeliveryPreviewError::policy(
            "this recipient requires encryption but no usable key is available"
        ))
    ));
    assert_eq!(
        compose.blocked_delivery(),
        Some("this recipient requires encryption but no usable key is available")
    );
}

fn suggestion(name: &str, email: &str) -> RecipientSuggestion {
    RecipientSuggestion {
        address: Address::new(Some(name.to_string()), email),
        sources: vec![SuggestionSource::SavedContact],
        accounts: Vec::new(),
    }
}

fn compose_with(field: ComposeField, text: &str) -> (ComposeState, RecipientRequestKey) {
    let mut compose = ComposeState::new(AccountId("a".into()));
    compose.apply_field(field, text.to_string());
    compose.set_recipient_caret(field, text.len());
    let key = compose
        .begin_recipient_query()
        .expect("an active recipient token");
    (compose, key)
}

#[test]
fn autocomplete_replaces_only_active_token() {
    let (mut compose, key) =
        compose_with(ComposeField::To, "\"Lovelace, Ada\" <ada@example.com>, gra");
    assert_eq!(key.query, "gra");
    assert!(compose.apply_suggestions(
        key.clone(),
        vec![suggestion("Grace Hopper", "grace@example.com")]
    ));

    let accepted = compose.accept_suggestion(&key, 0).expect("accept");

    assert_eq!(accepted.email, "grace@example.com");
    assert!(
        compose.to.starts_with(
            "\"Lovelace, Ada\" <ada@example.com>, \"Grace Hopper\" <grace@example.com>"
        ),
        "completed recipient must survive: {}",
        compose.to
    );
    let addresses = parse_addresses(&compose.to).expect("valid recipients");
    assert_eq!(addresses.len(), 2);
    assert_eq!(addresses[0].email, "ada@example.com");
    assert_eq!(addresses[1].email, "grace@example.com");
}

#[test]
fn quoted_comma_name_keeps_completed_recipient() {
    let completed = "\"Lovelace, Ada\" <ada@example.com>";
    let (mut compose, key) = compose_with(ComposeField::To, &format!("{completed}; gra"));
    assert_eq!(key.query, "gra");

    assert!(compose.apply_suggestions(
        key.clone(),
        vec![suggestion("Grace Hopper", "grace@example.com")]
    ));
    compose.accept_suggestion(&key, 0).expect("accept");

    assert!(
        compose.to.starts_with(completed),
        "the quoted comma must not split the completed recipient: {}",
        compose.to
    );
    let addresses = parse_addresses(&compose.to).expect("valid recipients");
    assert_eq!(addresses.len(), 2);
    assert_eq!(addresses[0].name.as_deref(), Some("Lovelace, Ada"));
    assert_eq!(addresses[1].email, "grace@example.com");
}

#[test]
fn stale_field_account_or_generation_is_rejected() {
    let suggestions = vec![suggestion("Grace Hopper", "grace@example.com")];

    let (mut stale_field, field_key) = compose_with(ComposeField::To, "gr");
    stale_field.set_recipient_caret(ComposeField::Cc, 0);
    assert!(!stale_field.apply_suggestions(field_key.clone(), suggestions.clone()));
    assert!(stale_field.accept_suggestion(&field_key, 0).is_err());

    let (mut stale_account, account_key) = compose_with(ComposeField::To, "gr");
    stale_account.account_id = AccountId("b".into());
    assert!(!stale_account.apply_suggestions(account_key.clone(), suggestions.clone()));
    assert!(stale_account.accept_suggestion(&account_key, 0).is_err());

    let (mut stale_generation, generation_key) = compose_with(ComposeField::To, "gr");
    stale_generation.recipient_generation = stale_generation.recipient_generation.wrapping_add(1);
    assert!(!stale_generation.apply_suggestions(generation_key.clone(), suggestions));
    assert!(
        stale_generation
            .accept_suggestion(&generation_key, 0)
            .is_err()
    );
}

#[test]
fn unicode_caret_never_slices_invalid_boundary() {
    let text = "\"Zoë\" <zoe@example.com>, 日本語";
    let mut compose = ComposeState::new(AccountId("a".into()));
    compose.apply_field(ComposeField::To, text.to_string());
    compose.set_recipient_caret(ComposeField::To, text.len());

    let inside_character = text.find('本').expect("multibyte token") + 1;
    let key = compose
        .recipient_request(inside_character)
        .expect("the whole grapheme token is active");

    assert_eq!(key.query, "日本語");
    assert!(text.is_char_boundary(key.token_start));
    assert!(text.is_char_boundary(key.token_end));
    assert_eq!(&text[key.token_start..key.token_end], "日本語");

    // No caret position, including ones inside a multibyte character or
    // beyond either end, may panic or yield a non-boundary span.
    for caret in 0..=text.len() + 3 {
        if let Some(key) = compose.recipient_request(caret) {
            assert!(text.is_char_boundary(key.token_start));
            assert!(text.is_char_boundary(key.token_end));
            let _ = &text[key.token_start..key.token_end];
        }
    }
}

#[test]
fn bcc_suggestions_do_not_modify_to_or_cc() {
    let mut compose = ComposeState::new(AccountId("a".into()));
    compose.apply_field(ComposeField::To, "keep@example.com".into());
    compose.apply_field(ComposeField::Cc, "cc@example.com".into());
    compose.apply_field(ComposeField::Bcc, "gr".into());
    compose.set_recipient_caret(ComposeField::Bcc, 2);
    let key = compose
        .begin_recipient_query()
        .expect("bcc recipient token");

    assert!(compose.apply_suggestions(
        key.clone(),
        vec![suggestion("Grace Hopper", "grace@example.com")]
    ));
    compose.accept_suggestion(&key, 0).expect("accept");

    assert_eq!(compose.to, "keep@example.com");
    assert_eq!(compose.cc, "cc@example.com");
    assert!(
        compose
            .bcc
            .starts_with("\"Grace Hopper\" <grace@example.com>"),
        "bcc was not updated: {}",
        compose.bcc
    );
}

#[test]
fn escape_dismisses_without_insertion() {
    let (mut compose, key) = compose_with(ComposeField::To, "gra");
    assert!(compose.apply_suggestions(
        key.clone(),
        vec![suggestion("Grace Hopper", "grace@example.com")]
    ));
    let before = compose.to.clone();

    assert!(compose.dismiss_suggestions(&key));

    assert_eq!(compose.to, before, "dismissal must not insert anything");
    assert!(compose.active_suggestion_key().is_none());
    assert!(
        !compose.apply_suggestions(key, vec![suggestion("Grace Hopper", "grace@example.com")]),
        "an in-flight result after dismissal is stale"
    );
}

#[test]
fn arrows_and_enter_match_touch_choice() {
    let options = vec![
        suggestion("Ada Lovelace", "ada@example.com"),
        suggestion("Grace Hopper", "grace@example.com"),
        suggestion("Katherine Johnson", "katherine@example.com"),
    ];

    let (mut keyboard, keyboard_key) = compose_with(ComposeField::To, "a");
    assert!(keyboard.apply_suggestions(keyboard_key.clone(), options.clone()));
    assert_eq!(keyboard.selected_suggestion_index(), Some(0));
    assert!(keyboard.highlight_suggestion(&keyboard_key, 1));
    assert_eq!(keyboard.selected_suggestion_index(), Some(1));
    let keyboard_index = keyboard
        .selected_suggestion_index()
        .expect("highlighted row");
    let keyboard_address = keyboard
        .accept_suggestion(&keyboard_key, keyboard_index)
        .expect("keyboard accept");

    let (mut touch, touch_key) = compose_with(ComposeField::To, "a");
    assert!(touch.apply_suggestions(touch_key.clone(), options));
    let touch_address = touch
        .accept_suggestion(&touch_key, 1)
        .expect("touch accept");

    assert_eq!(keyboard_address, touch_address);
    assert_eq!(keyboard.to, touch.to);
}

#[test]
fn typing_alone_does_not_record_selection() {
    let (mut compose, key) = compose_with(ComposeField::To, "gr");
    assert!(compose.apply_suggestions(
        key.clone(),
        vec![suggestion("Grace Hopper", "grace@example.com")]
    ));
    assert!(
        compose.pending_selection.is_none(),
        "receiving suggestions must never record a selection"
    );

    compose.apply_field(ComposeField::To, "gra".into());
    assert!(
        compose.pending_selection.is_none(),
        "typing must never record a selection"
    );

    compose.set_recipient_caret(ComposeField::To, 3);
    let key = compose
        .begin_recipient_query()
        .expect("recipient token after typing");
    assert!(compose.apply_suggestions(
        key.clone(),
        vec![suggestion("Grace Hopper", "grace@example.com")]
    ));
    compose.accept_suggestion(&key, 0).expect("explicit accept");

    assert_eq!(
        compose
            .take_pending_selection()
            .expect("explicit acceptance is recordable")
            .email,
        "grace@example.com"
    );
    assert!(compose.take_pending_selection().is_none());
}

#[test]
fn tapping_a_suggestion_survives_pointer_events_outside_the_field() {
    use crate::components::recipient_suggestions::should_publish_caret;

    let (mut compose, key) = compose_with(ComposeField::To, "gra");
    assert!(compose.apply_suggestions(
        key.clone(),
        vec![suggestion("Grace Hopper", "grace@example.com")]
    ));

    // Iced delivers the press/release that lands on the suggestion row to
    // the field wrapper too. Because the pointer is outside the field's
    // bounds, the wrapper must not publish a caret (which would call
    // `begin_recipient_query` and invalidate the row's captured key).
    assert!(!should_publish_caret(true, false));

    let accepted = compose
        .accept_suggestion(&key, 0)
        .expect("the tapped row still matches the active request");
    assert_eq!(accepted.email, "grace@example.com");
    assert_eq!(compose.recipient_generation, key.generation.wrapping_add(1));
}

#[test]
fn token_text_drift_is_rejected_without_a_generation_bump() {
    let (mut compose, key) = compose_with(ComposeField::To, "gra");
    assert!(compose.apply_suggestions(
        key.clone(),
        vec![suggestion("Grace Hopper", "grace@example.com")]
    ));

    // A paste/edit that changes the token must be rejected even if the
    // caller forgot to advance the generation; staleness also checks the
    // byte span's current text.
    compose.set_field_value(ComposeField::To, "grac".to_string());
    assert_eq!(compose.recipient_generation, key.generation);
    assert!(!compose.is_current_recipient_request(&key));
    assert!(!compose.apply_suggestions(
        key.clone(),
        vec![suggestion("Grace Hopper", "grace@example.com")]
    ));
    assert!(compose.accept_suggestion(&key, 0).is_err());
}

#[test]
fn focus_loss_dismisses_a_visible_list() {
    let (mut compose, key) = compose_with(ComposeField::To, "gra");
    assert!(compose.apply_suggestions(
        key.clone(),
        vec![suggestion("Grace Hopper", "grace@example.com")]
    ));
    assert!(compose.active_suggestion_key().is_some());

    compose.recipient_focus_lost();

    assert!(compose.active_suggestion_key().is_none());
    assert_eq!(compose.recipient_field, None);
    assert!(compose.accept_suggestion(&key, 0).is_err());
}

#[test]
fn keyboard_choice_uses_the_highlighted_row() {
    let (mut compose, key) = compose_with(ComposeField::To, "a");
    assert!(compose.apply_suggestions(
        key.clone(),
        vec![
            suggestion("Ada Lovelace", "ada@example.com"),
            suggestion("Grace Hopper", "grace@example.com"),
        ]
    ));
    // ArrowDown and Enter can arrive in the same batch. The keyboard
    // message carries `None`, so the choice resolves the current highlight
    // after the move was applied instead of a stale view-time index.
    assert!(compose.highlight_suggestion(&key, 1));
    let accepted = compose
        .choose_suggestion(&key, None)
        .expect("keyboard accept");
    assert_eq!(accepted.email, "grace@example.com");
}

#[test]
fn parsing_accepts_names_quotes_and_multiple_recipients() {
    let addresses = parse_addresses(
        "\"Lovelace, Ada\" <ada@example.com>, charles@example.com; grace@example.com",
    )
    .expect("valid recipients");

    assert_eq!(addresses.len(), 3);
    assert_eq!(addresses[0].name.as_deref(), Some("Lovelace, Ada"));
    assert_eq!(addresses[0].email, "ada@example.com");
    assert_eq!(addresses[1].email, "charles@example.com");
    assert_eq!(addresses[2].email, "grace@example.com");
}

#[test]
fn invalid_recipients_are_reported_before_sending() {
    assert!(parse_addresses("not an address").is_err());
    assert!(parse_addresses("ada@").is_err());
    assert!(parse_addresses("@example.com").is_err());
    assert!(parse_addresses("").unwrap().is_empty());
}

#[test]
fn ui_validation_is_intentionally_lenient_about_domains() {
    // The core's MIME builder is the final validator. This address passes
    // the form but lettre rejects the consecutive dots, exercising the outbox's
    // terminal-failure path.
    assert!(parse_addresses("ada..b@example.com").is_ok());
}

#[test]
fn compose_round_trips_addresses_and_body() {
    let message = OutgoingMessage {
        account_id: AccountId("a".into()),
        to: vec![Address::new(
            Some("Charles Babbage".into()),
            "charles@example.com",
        )],
        cc: vec![Address::new(None, "grace@example.com")],
        bcc: Vec::new(),
        subject: "Report".into(),
        body: "Line one\nLine two".into(),
        in_reply_to: Some("<parent@example.com>".into()),
        references: vec!["<root@example.com>".into()],
    };

    let state = ComposeState::from_message(message.clone(), None);
    assert_eq!(state.title(), "Reply");
    let outgoing = state.outgoing().expect("valid form");
    assert_eq!(outgoing.to, message.to);
    assert_eq!(outgoing.cc, message.cc);
    assert_eq!(outgoing.subject, message.subject);
    assert_eq!(outgoing.body, message.body);
    assert_eq!(outgoing.in_reply_to, message.in_reply_to);
    assert_eq!(outgoing.references, message.references);
}

#[test]
fn closing_a_compose_form_keeps_non_empty_text_to_save() {
    let mut compose = ComposeState::new(AccountId("a".into()));
    assert!(compose.is_empty(), "a fresh form closes immediately");

    compose.body = text_editor::Content::with_text("hello");
    assert!(!compose.is_empty(), "typed text must be saved, not dropped");

    compose.body = text_editor::Content::new();
    compose.subject = "   ".into();
    assert!(compose.is_empty(), "whitespace alone is still empty");
}

#[test]
fn a_saved_draft_is_titled_as_a_draft() {
    let state = ComposeState::from_message(
        OutgoingMessage {
            account_id: AccountId("a".into()),
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Notes".into(),
            body: String::new(),
            in_reply_to: None,
            references: Vec::new(),
        },
        Some(OutboxId("draft".into())),
    );
    assert_eq!(state.title(), "Draft");
    assert_eq!(state.id, Some(OutboxId("draft".into())));
}

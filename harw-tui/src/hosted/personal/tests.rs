use super::*;
use ratatui::{Terminal, backend::TestBackend};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn chat() -> View {
    View {
        title: "Sol · Gespräch".into(),
        subtitle: "personal-2 · pinned · verfügbar".into(),
        rows: vec!["Du  ·  Frage".into(), "Sol  ·  Vertrauliche Antwort".into()],
        submit_review: Some("review".into()),
        latest: true,
        ..View::default()
    }
}

#[test]
fn revoked_projection_drops_draft_and_painted_message() -> io::Result<()> {
    let mut screen = Screen::default();
    let mut terminal = Terminal::new(TestBackend::new(72, 22))?;
    screen.show(Ok(chat()));
    screen.insert("private draft");
    terminal.draw(|frame| render::draw(frame, &mut screen))?;
    let pixels = |terminal: &Terminal<TestBackend>| {
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    };
    assert!(pixels(&terminal).contains("Vertrauliche Antwort"));
    screen.show(Err("Widerrufen".into()));
    terminal.draw(|frame| render::draw(frame, &mut screen))?;
    let content = pixels(&terminal);
    assert!(!content.contains("private draft") && !content.contains("Sol"));
    assert!(!content.contains("Vertrauliche Antwort"));
    assert!(content.contains("Widerrufen"));
    assert!(screen.draft.is_empty());
    assert!(screen.key(key(KeyCode::Enter)).is_none());
    Ok(())
}

#[test]
fn composer_handles_graphemes_and_never_treats_slashes_or_paste_as_commands() {
    let mut screen = Screen::default();
    screen.show(Ok(chat()));
    screen.insert("/exec\r\nα");
    screen.insert("a\u{0301}");
    screen.key(key(KeyCode::Backspace));
    assert_eq!(screen.draft.as_str(), "/exec\nα");
    screen.insert("\x1b[2J");
    screen.insert(&"x".repeat(MAX_ASSISTANT_SUBMIT_TEXT_BYTES));
    assert_eq!(screen.draft.as_str(), "/exec\nα");
    let request = screen.key(key(KeyCode::Enter));
    assert!(matches!(request, Some(Command::Submit {text, review})
        if text.as_str() == "/exec\nα" && review == "review"));
    assert!(screen.key(key(KeyCode::Enter)).is_none());
}

#[test]
fn change_requires_two_distinct_presses_and_enter_repeats_are_harmless() -> io::Result<()> {
    let mut terminal = Terminal::new(TestBackend::new(72, 22))?;
    let mut screen = Screen::default();
    screen.show(Ok(View {
        options: vec![OptionRow {
            label: "Pausieren".into(),
            command: Command::Transition {
                pause: true,
                review: "7".into(),
            },
            confirmation: Some("Pausieren?".into()),
        }],
        ..View::default()
    }));
    assert!(screen.key(key(KeyCode::Enter)).is_none());
    assert!(screen.key(key(KeyCode::Char('y'))).is_none());
    terminal.draw(|frame| render::draw(frame, &mut screen))?;
    let mut repeat = key(KeyCode::Char('y'));
    repeat.kind = KeyEventKind::Repeat;
    assert!(screen.key(repeat).is_none());
    assert!(screen.key(key(KeyCode::Esc)).is_none());
    assert!(screen.key(key(KeyCode::Char('y'))).is_none());
    assert!(screen.key(key(KeyCode::Enter)).is_none());
    terminal.draw(|frame| render::draw(frame, &mut screen))?;
    assert!(matches!(screen.key(key(KeyCode::Char('y'))),
        Some(Command::Transition {pause: true, review}) if review == "7"));
    Ok(())
}

#[test]
fn terminal_and_cli_share_control_escaping() {
    let view = View {
        title: "safe\u{202e}".into(),
        rows: vec!["a\x1b]52;c;secret\x07\ntext".into()],
        ..View::default()
    };
    let text = view.text();
    assert!(text.contains("\ntext"));
    assert!(!text.contains(['\x1b', '\x07', '\u{202e}']));
}

#[test]
fn long_prompt_must_be_read_to_the_end_before_confirming() -> io::Result<()> {
    let mut screen = Screen::default();
    let mut terminal = Terminal::new(TestBackend::new(24, 12))?;
    screen.show(Ok(chat()));
    screen.confirm(
        "Review the exact selected identity and the limits of this action. ".repeat(5),
        Command::Transition {
            pause: true,
            review: "single binding".into(),
        },
    );
    terminal.draw(|frame| render::draw(frame, &mut screen))?;
    assert!(screen.maximum > 0);
    assert!(screen.key(key(KeyCode::Char('y'))).is_none());
    for _ in 0..screen.maximum {
        assert!(screen.key(key(KeyCode::Down)).is_none());
    }
    assert!(screen.key(key(KeyCode::Char('y'))).is_none());
    terminal.draw(|frame| render::draw(frame, &mut screen))?;
    assert!(matches!(
        screen.key(key(KeyCode::Char('Y'))),
        Some(Command::Transition { pause: true, .. })
    ));
    Ok(())
}

#[test]
fn navigation_retires_old_drafts_and_locks_input_during_refresh() -> Result<(), String> {
    let mut screen = Screen::default();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    screen.show(Ok(chat()));
    screen.insert("private draft");
    assert!(screen.key(key(KeyCode::F(2))).is_none());
    assert!(screen.confirmation.is_some());
    screen.request(Command::Directory, &sender)?;
    assert!(matches!(receiver.try_recv(), Ok(Command::Directory)));
    assert!(screen.waiting && screen.draft.is_empty());
    assert!(screen.confirmation.is_none() && screen.view.rows.is_empty());
    screen.insert("accidental input");
    assert!(screen.draft.is_empty());
    assert!(screen.key(key(KeyCode::Enter)).is_none());
    Ok(())
}

#[test]
fn rendered_error_uses_selected_interface_language_without_translating_messages() {
    for language in harw_config::UiLanguage::ALL {
        let mut screen = Screen::default();
        crate::i18n::with_language(language, || {
            screen.show(Err("Exact source text {id}".to_string()));
        });
        assert_eq!(screen.view.rows, ["Exact source text {id}"]);
        assert_eq!(
            screen.view.title,
            crate::i18n::tr_for(language, "personal.closed", "")
        );
        assert_eq!(
            screen.view.status,
            crate::i18n::tr_for(language, "personal.retry", "")
        );
    }
}

#[test]
fn expired_view_cannot_dispatch_a_draft_while_render_is_pending() {
    let mut screen = Screen::default();
    screen.show(Ok(chat()));
    screen.insert("private draft");
    screen.view.valid_until = Some(Instant::now());
    assert!(screen.view.expired());
    assert!(screen.key(key(KeyCode::Enter)).is_none());
}

#[test]
fn setup_uses_a_separate_explicit_request_and_protects_unsent_input() {
    let mut screen = Screen::default();
    screen.show(Ok(chat()));
    let setup = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL);
    assert!(matches!(screen.key(setup), Some(Command::Setup)));
    screen.show(Ok(chat()));
    screen.insert("unsent");
    assert!(screen.key(setup).is_none());
    assert_eq!(&*screen.draft, "unsent");
    assert!(screen.key(key(KeyCode::Esc)).is_none());
    assert_eq!(&*screen.draft, "unsent");
}

#[test]
fn editor_keeps_private_body_out_of_the_chat_and_requires_a_measured_review() -> io::Result<()> {
    let mut terminal = Terminal::new(TestBackend::new(72, 22))?;
    let mut screen = Screen::default();
    let mut view = chat();
    view.options.push(OptionRow {
        label: "Edit".into(),
        command: Command::EditNote(NoteEditor::Replace {
            id: "sample".into(),
            expected: 4,
            text: Zeroizing::new("one".into()),
            review: "private-review".into(),
        }),
        confirmation: None,
    });
    screen.show(Ok(view));
    assert!(screen.key(key(KeyCode::Enter)).is_none());
    assert!(screen.view.submit_review.is_none());
    assert!(!screen.view.latest);
    screen.insert("\r\n/exec text");
    assert!(screen.key(key(KeyCode::Enter)).is_none());
    assert!(screen.key(key(KeyCode::Char('y'))).is_none());
    screen.insert("stale paste");
    terminal.draw(|frame| render::draw(frame, &mut screen))?;
    assert!(matches!(screen.key(key(KeyCode::Char('y'))),
        Some(Command::Notebook(NotebookCommand::Save {id,expected:4,text,review}))
        if id=="sample" && text.as_str()=="one\n/exec text" && review=="private-review"));
    Ok(())
}

#[test]
fn new_note_and_private_search_are_separate_from_conversation_submission() {
    let mut screen = Screen::default();
    screen.show(Ok(chat()));
    screen.edit_note(NoteEditor::Create {
        review: "create".into(),
    });
    screen.insert("../bad\nprivate");
    assert!(screen.key(key(KeyCode::Enter)).is_none());
    assert!(screen.confirmation.is_none());
    screen.edit_note(NoteEditor::Create {
        review: "create".into(),
    });
    screen.insert("meeting-2027\n");
    screen.insert(&"a".repeat(8192));
    assert!(screen.key(key(KeyCode::Enter)).is_none());
    assert!(
        matches!(&screen.confirmation, Some((_,Command::Notebook(NotebookCommand::Save{
        expected:0, text,..
    }))) if text.len()==8192)
    );
    assert!(screen.key(key(KeyCode::Esc)).is_none());
    screen.show(Ok(View::default()));
    screen.edit_note(NoteEditor::Search {
        archived: true,
        review: "read".into(),
    });
    screen.insert("search term");
    assert!(
        matches!(screen.key(key(KeyCode::Enter)),Some(Command::Notebook(
        NotebookCommand::List{archived:true,query,offset:0,review:Some(token)}
    )) if query.as_str()=="search term" && token=="read")
    );
    screen.show(Err("Revoked".into()));
    assert!(screen.draft.is_empty() && screen.editor.is_none());
}

#[test]
fn live_status_preserves_draft_and_cannot_paint_a_different_selection() -> io::Result<()> {
    let (updates, receiver) = tokio::sync::watch::channel(ActivityUpdate::Checking);
    let mut screen = Screen::default();
    let mut view = chat();
    view.activity = Some(receiver);
    screen.show(Ok(view));
    screen.insert("still writing");
    assert!(screen.read_activity());
    updates.send_replace(ActivityUpdate::Status {
        line: "WorkDriver 27".into(),
        valid_until: Instant::now() + Duration::from_secs(30),
    });
    let mut terminal = Terminal::new(TestBackend::new(72, 22))?;
    assert!(screen.read_activity());
    terminal.draw(|frame| render::draw(frame, &mut screen))?;
    let content = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(content.contains("WorkDriver 27"));
    assert_eq!(screen.draft.as_str(), "still writing");
    updates.send_replace(ActivityUpdate::Status {
        line: "expired job".into(),
        valid_until: Instant::now(),
    });
    assert!(screen.read_activity());
    assert!(matches!(screen.activity, Some(ActivityUpdate::Unavailable)));
    assert_eq!(screen.draft.as_str(), "still writing");
    updates.send_replace(ActivityUpdate::Revoked);
    assert!(screen.read_activity());
    assert!(screen.draft.is_empty());
    assert!(screen.view.submit_review.is_none());
    assert!(updates.is_closed());
    screen.show(Ok(chat()));
    assert!(!screen.read_activity());
    assert!(screen.activity.is_none());
    Ok(())
}

#[test]
fn page_scroll_preserves_a_visible_overlap_during_long_review() -> io::Result<()> {
    let mut terminal = Terminal::new(TestBackend::new(40, 18))?;
    let mut screen = Screen::default();
    screen.show(Ok(chat()));
    screen.confirm("Line\n".repeat(90), Command::Latest);
    terminal.draw(|frame| render::draw(frame, &mut screen))?;
    let step = screen.page_step;
    assert!(step > 1 && step < screen.maximum);
    assert!(screen.key(key(KeyCode::PageDown)).is_none());
    assert_eq!(screen.scroll, step);
    assert!(screen.key(key(KeyCode::Char('y'))).is_none());
    assert!(screen.key(key(KeyCode::PageUp)).is_none());
    assert_eq!(screen.scroll, 0);
    Ok(())
}

#[test]
fn operator_view_requires_an_empty_composer_and_its_own_current_visit() {
    let mut screen = Screen::default();
    let open = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
    screen.show(Ok(chat()));
    screen.insert("draft");
    screen.key(key(KeyCode::Home));
    assert!(screen.key(open).is_none());
    assert_eq!(screen.draft.as_str(), "raft");
    screen.show(Ok(chat()));
    assert!(matches!(screen.key(open), Some(Command::Assigned)));
    screen.show(Ok(View {
        current_visit: Some(Box::new(|| false)),
        ..View::default()
    }));
    assert!(screen.view.expired());
    assert!(screen.key(open).is_none());
}

#[test]
fn explicit_message_choice_is_private_preview_and_never_steals_a_draft() {
    let mut screen = Screen::default();
    let mut view = chat();
    view.note_choices.push(OptionRow {
        label: "One complete message".into(),
        command: Command::SuggestNote {
            item: "turn".into(),
            review: "proof".into(),
            confirm: None,
        },
        confirmation: None,
    });
    screen.show(Ok(view));
    let choose = || KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
    screen.insert("draft");
    assert!(screen.key(choose()).is_none());
    assert_eq!(screen.draft.as_str(), "draft");
    assert!(screen.view.submit_review.is_some());
    screen.draft.clear();
    screen.cursor = 0;
    assert!(screen.key(choose()).is_none());
    assert!(screen.view.submit_review.is_none());
    assert!(
        matches!(screen.key(key(KeyCode::Enter)),Some(Command::SuggestNote{item,review,confirm:None}) if item=="turn" && review=="proof")
    );
    screen.show(Err("withdrawn".into()));
    assert!(screen.view.note_choices.is_empty());
}

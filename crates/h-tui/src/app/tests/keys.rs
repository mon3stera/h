//! Keys, commands, pasting, scrolling, and the mouse wheel.

use h_core::input::Image;
use ratatui::crossterm::event::{MouseEvent, MouseEventKind};

use crate::ui::RenderUnit;

use super::*;

#[tokio::test]
async fn ctrl_c_quits() {
    let (mut app, _) = app_with_size(40, 10);
    let (committer, _rx) = mpsc::channel(1);

    assert_eq!(
        app.handle_key(press(KeyCode::Char('c'), KeyModifiers::CONTROL), &committer)
            .await,
        Flow::Quit
    );
}

#[tokio::test]
async fn escape_sends_a_turn_cancellation() {
    let (mut app, _) = app_with_size(40, 10);
    let (committer, mut received) = mpsc::channel(1);

    assert_eq!(
        app.handle_key(press(KeyCode::Esc, KeyModifiers::NONE), &committer)
            .await,
        Flow::Continue
    );
    assert!(matches!(received.recv().await, Some(AgentCommand::Cancel)));
}

#[tokio::test]
async fn a_submitted_prompt_is_echoed_and_sent() {
    let (mut app, _) = app_with_size(40, 10);
    let (committer, mut received) = mpsc::channel(1);

    for character in "hello".chars() {
        app.handle_key(
            press(KeyCode::Char(character), KeyModifiers::NONE),
            &committer,
        )
        .await;
    }
    app.handle_key(press(KeyCode::Enter, KeyModifiers::ALT), &committer)
        .await;

    assert!(
        matches!(received.recv().await, Some(AgentCommand::Prompt(input)) if input.text() == "hello")
    );
    assert!(
        matches!(app.state.units.as_slice(), [RenderUnit::Prompt(text)] if text == "hello"),
        "the view has to echo the user's own turn"
    );
}

#[tokio::test]
async fn an_attachment_prevents_slash_text_from_becoming_a_command() {
    let (mut app, _) = app_with_size(48, 10);
    let (committer, mut received) = mpsc::channel(1);

    app.handle_paste("/clear");
    app.input
        .add_image(Image::new("image/png", [1, 2, 3], 32, 32).unwrap());
    app.handle_key(press(KeyCode::Enter, KeyModifiers::ALT), &committer)
        .await;

    let Some(AgentCommand::Prompt(input)) = received.recv().await else {
        panic!("an image-bearing slash prompt must remain a prompt");
    };

    assert_eq!(input.text(), "/clear");
    assert_eq!(input.image_count(), 1);
    assert!(app.pending_command.is_none());
}

#[test]
fn bracketed_paste_inserts_text_at_the_cursor() {
    let (mut app, _) = app_with_size(48, 10);

    app.handle_paste("pasted\ntext");

    assert_eq!(app.input.text(), "pasted\ntext");
}

#[tokio::test]
async fn a_slash_shows_commands_and_descriptions() {
    let (mut app, mut terminal) = app_with_size(48, 10);
    let (committer, _rx) = mpsc::channel(1);

    app.handle_key(press(KeyCode::Char('/'), KeyModifiers::NONE), &committer)
        .await;

    let rows = drawn(&mut app, &mut terminal);

    assert!(
        rows.iter()
            .any(|row| row.contains("❯ /clear    start a new session")),
        "{rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.contains("/compact  compact this session")),
        "{rows:?}"
    );
}

#[tokio::test]
async fn command_prefixes_filter_the_menu() {
    let (mut app, mut terminal) = app_with_size(48, 10);
    let (committer, _rx) = mpsc::channel(1);

    for character in "/co".chars() {
        app.handle_key(
            press(KeyCode::Char(character), KeyModifiers::NONE),
            &committer,
        )
        .await;
    }

    let rows = drawn(&mut app, &mut terminal);

    assert!(rows.iter().any(|row| row.contains("/compact")), "{rows:?}");
    assert!(!rows.iter().any(|row| row.contains("/clear")), "{rows:?}");
}

#[tokio::test]
async fn command_selection_is_sent_without_becoming_a_prompt() {
    let (mut app, _) = app_with_size(48, 10);
    let (committer, mut received) = mpsc::channel(1);

    app.handle_key(press(KeyCode::Char('/'), KeyModifiers::NONE), &committer)
        .await;
    app.handle_key(press(KeyCode::Down, KeyModifiers::NONE), &committer)
        .await;
    app.handle_key(press(KeyCode::Enter, KeyModifiers::NONE), &committer)
        .await;

    assert!(matches!(
        received.recv().await,
        Some(AgentCommand::Run(Command::Compact))
    ));
    assert!(app.state.units.is_empty());
    assert_eq!(app.input.text(), "");
}

#[tokio::test]
async fn compact_shows_progress_and_blocks_submissions_until_finished() {
    let (mut app, mut terminal) = app_with_size(48, 10);
    let (committer, mut received) = mpsc::channel(2);

    app.handle_key(press(KeyCode::Char('/'), KeyModifiers::NONE), &committer)
        .await;
    app.handle_key(press(KeyCode::Down, KeyModifiers::NONE), &committer)
        .await;
    app.handle_key(press(KeyCode::Enter, KeyModifiers::NONE), &committer)
        .await;

    assert!(matches!(
        received.recv().await,
        Some(AgentCommand::Run(Command::Compact))
    ));

    let rows = drawn(&mut app, &mut terminal);
    assert!(
        rows.iter()
            .any(|row| row.contains("compacting...") && row.contains("input disabled")),
        "{rows:?}"
    );

    app.handle_key(press(KeyCode::Char('x'), KeyModifiers::NONE), &committer)
        .await;
    app.handle_key(press(KeyCode::Enter, KeyModifiers::ALT), &committer)
        .await;

    assert_eq!(app.input.text(), "");
    assert!(
        received.try_recv().is_err(),
        "no prompt or command may queue behind compaction"
    );

    app.handle_agent_event(AgentViewEvent::CommandFinished(Command::Compact));
    app.handle_key(press(KeyCode::Char('x'), KeyModifiers::NONE), &committer)
        .await;

    assert_eq!(app.input.text(), "x");
    assert!(
        drawn(&mut app, &mut terminal)
            .iter()
            .all(|row| !row.contains("compacting..."))
    );
}

#[tokio::test]
async fn clear_blocks_new_input_until_the_session_boundary_finishes() {
    let (mut app, _) = app_with_size(48, 10);
    let (committer, mut received) = mpsc::channel(1);

    app.handle_key(press(KeyCode::Char('/'), KeyModifiers::NONE), &committer)
        .await;
    app.handle_key(press(KeyCode::Enter, KeyModifiers::NONE), &committer)
        .await;

    assert!(matches!(
        received.recv().await,
        Some(AgentCommand::Run(Command::Clear))
    ));

    app.handle_key(press(KeyCode::Char('x'), KeyModifiers::NONE), &committer)
        .await;
    assert_eq!(app.input.text(), "");

    app.handle_agent_event(AgentViewEvent::CommandFinished(Command::Clear));
    app.handle_key(press(KeyCode::Char('x'), KeyModifiers::NONE), &committer)
        .await;

    assert_eq!(app.input.text(), "x");
}

#[tokio::test]
async fn tab_completes_the_selected_command() {
    let (mut app, _) = app_with_size(48, 10);
    let (committer, mut received) = mpsc::channel(1);

    for character in "/co".chars() {
        app.handle_key(
            press(KeyCode::Char(character), KeyModifiers::NONE),
            &committer,
        )
        .await;
    }
    app.handle_key(press(KeyCode::Tab, KeyModifiers::NONE), &committer)
        .await;

    assert_eq!(app.input.text(), "/compact");
    assert!(
        received.try_recv().is_err(),
        "completion must not execute it"
    );
}

#[tokio::test]
async fn escape_dismisses_the_command_menu_before_cancelling() {
    let (mut app, mut terminal) = app_with_size(48, 10);
    let (committer, mut received) = mpsc::channel(1);

    app.handle_key(press(KeyCode::Char('/'), KeyModifiers::NONE), &committer)
        .await;
    app.handle_key(press(KeyCode::Esc, KeyModifiers::NONE), &committer)
        .await;

    let rows = drawn(&mut app, &mut terminal);

    assert!(!rows.iter().any(|row| row.contains("/clear")), "{rows:?}");
    assert!(received.try_recv().is_err(), "Esc only dismissed the menu");
}

#[tokio::test]
async fn effort_command_guides_selection_and_submits_chosen_level() {
    use h_core::config::ReasoningEffort;

    let (mut app, _) = app_with_size(48, 12);
    let (committer, mut received) = mpsc::channel(1);

    for character in "/ef".chars() {
        app.handle_key(
            press(KeyCode::Char(character), KeyModifiers::NONE),
            &committer,
        )
        .await;
    }
    // Pressing Enter on `/effort` completes to `/effort ` so the user can choose a level.
    app.handle_key(press(KeyCode::Enter, KeyModifiers::NONE), &committer)
        .await;
    assert_eq!(app.input.text(), "/effort ");
    assert!(received.try_recv().is_err());

    app.handle_key(press(KeyCode::Char('h'), KeyModifiers::NONE), &committer)
        .await;
    app.handle_key(press(KeyCode::Enter, KeyModifiers::NONE), &committer)
        .await;

    assert!(matches!(
        received.recv().await,
        Some(AgentCommand::Run(Command::Effort(ReasoningEffort::High)))
    ));
}

#[tokio::test]
async fn invalid_effort_argument_shows_usage_instead_of_sending_prompt() {
    let (mut app, _) = app_with_size(48, 10);
    let (committer, mut received) = mpsc::channel(1);

    for character in "/effort bogus".chars() {
        app.handle_key(
            press(KeyCode::Char(character), KeyModifiers::NONE),
            &committer,
        )
        .await;
    }
    app.handle_key(press(KeyCode::Enter, KeyModifiers::ALT), &committer)
        .await;

    assert!(received.try_recv().is_err());
    assert!(app.state.units.iter().any(|unit| matches!(
        unit,
        RenderUnit::Err(message) if message.contains("Usage: /effort")
    )));
}

#[tokio::test]
async fn typing_does_not_scroll_the_transcript() {
    let (mut app, _) = app_with_size(40, 10);
    let (committer, _rx) = mpsc::channel(1);

    app.handle_key(press(KeyCode::Up, KeyModifiers::NONE), &committer)
        .await;

    assert!(
        app.transcript.is_pinned(),
        "a bare arrow belongs to the prompt box"
    );
}

#[tokio::test]
async fn shift_up_scrolls_the_transcript() {
    let (mut app, mut terminal) = app_with_size(40, 20);
    let (committer, _rx) = mpsc::channel(1);

    for index in 0..50 {
        app.state
            .units
            .push(RenderUnit::Prompt(format!("prompt {index}")));
    }
    app.state.revision += 1;
    drawn(&mut app, &mut terminal);

    app.handle_key(press(KeyCode::Up, KeyModifiers::SHIFT), &committer)
        .await;

    assert!(!app.transcript.is_pinned());
}

#[tokio::test]
async fn submitting_returns_to_the_newest_output() {
    let (mut app, mut terminal) = app_with_size(40, 20);
    let (committer, _rx) = mpsc::channel(1);

    for index in 0..50 {
        app.state
            .units
            .push(RenderUnit::Prompt(format!("prompt {index}")));
    }
    app.state.revision += 1;
    drawn(&mut app, &mut terminal);
    app.handle_key(press(KeyCode::Up, KeyModifiers::SHIFT), &committer)
        .await;

    for character in "hi".chars() {
        app.handle_key(
            press(KeyCode::Char(character), KeyModifiers::NONE),
            &committer,
        )
        .await;
    }
    app.handle_key(press(KeyCode::Enter, KeyModifiers::ALT), &committer)
        .await;

    assert!(app.transcript.is_pinned());
}

fn wheel(kind: MouseEventKind) -> MouseEvent {
    MouseEvent {
        kind,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn the_wheel_scrolls_the_transcript() {
    let (mut app, mut terminal) = app_with_size(40, 20);

    for index in 0..50 {
        app.state
            .units
            .push(RenderUnit::Prompt(format!("prompt {index}")));
    }
    app.state.revision += 1;
    drawn(&mut app, &mut terminal);

    app.handle_mouse(wheel(MouseEventKind::ScrollUp));
    assert!(!app.transcript.is_pinned(), "up moves away from the newest");

    app.handle_mouse(wheel(MouseEventKind::ScrollDown));
    app.handle_mouse(wheel(MouseEventKind::ScrollDown));
    assert!(
        app.transcript.is_pinned(),
        "coming back down resumes following"
    );
}

#[test]
fn other_mouse_events_are_ignored() {
    let (mut app, mut terminal) = app_with_size(40, 20);

    for index in 0..50 {
        app.state
            .units
            .push(RenderUnit::Prompt(format!("prompt {index}")));
    }
    app.state.revision += 1;
    drawn(&mut app, &mut terminal);

    app.handle_mouse(wheel(MouseEventKind::Moved));

    assert!(
        app.transcript.is_pinned(),
        "only the wheel scrolls; a move must not"
    );
}

#[tokio::test]
async fn ctrl_o_toggles_verbose_mode_and_updates_transcript_and_status_line() {
    use crate::ui::StartupInfo;
    use h_core::tool::{
        DiffLine, DiffLineKind, DisplayBlock, Presentation, ToolCallId, ToolCallStatus,
    };

    let (mut app, mut terminal) = app_with_size(80, 20);
    let (committer, _rx) = mpsc::channel(1);
    app.state.startup = Some(StartupInfo {
        model: "gpt-5.4".to_owned(),
        thinking_effort: Some("high".to_owned()),
    });
    app.state.push_unit(RenderUnit::Tool(Presentation {
        call_id: ToolCallId("call-1".to_owned()),
        name: "Edit".to_owned(),
        label: "built-in".to_owned(),
        target: Some("src/main.rs".to_owned()),
        status: ToolCallStatus::Succeeded,
        blocks: vec![DisplayBlock::Summary("-1 +1 lines".to_owned())],
        detail_blocks: vec![DisplayBlock::Diff {
            lines: vec![
                DiffLine {
                    number: 10,
                    kind: DiffLineKind::Removed,
                    text: "old_value".to_owned(),
                },
                DiffLine {
                    number: 10,
                    kind: DiffLineKind::Added,
                    text: "new_value".to_owned(),
                },
            ],
        }],
    }));

    assert!(!app.state.verbose);
    let compact_screen = drawn(&mut app, &mut terminal).join("\n");
    assert!(compact_screen.contains("-1 +1 lines"));
    assert!(!compact_screen.contains("old_value"));
    assert!(!compact_screen.contains("verbose"));

    app.handle_key(press(KeyCode::Char('o'), KeyModifiers::CONTROL), &committer)
        .await;
    assert!(app.state.verbose);
    let verbose_screen = drawn(&mut app, &mut terminal).join("\n");
    assert!(verbose_screen.contains("old_value"));
    assert!(verbose_screen.contains("new_value"));
    assert!(verbose_screen.contains("verbose"));

    app.handle_key(press(KeyCode::Char('o'), KeyModifiers::CONTROL), &committer)
        .await;
    assert!(!app.state.verbose);
    let back_to_compact = drawn(&mut app, &mut terminal).join("\n");
    assert!(!back_to_compact.contains("old_value"));
    assert!(!back_to_compact.contains("verbose"));
}

#[tokio::test]
async fn super_alt_and_ctrl_arrows_jump_between_turn_boundaries() {
    let (mut app, mut terminal) = app_with_size(60, 12);
    let (committer, _) = mpsc::channel(4);

    let filler = (0..10)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    for turn in 1..=3 {
        app.state
            .units
            .push(RenderUnit::Prompt(format!("prompt {turn}")));
        app.state
            .units
            .push(RenderUnit::Text(format!("turn {turn} final\n{filler}")));
        app.state
            .units
            .push(RenderUnit::Done(std::time::Duration::from_secs(1), None));
    }
    app.state.revision += 1;
    drawn(&mut app, &mut terminal);
    assert!(app.transcript.is_pinned());

    for modifier in [KeyModifiers::SUPER, KeyModifiers::ALT, KeyModifiers::CONTROL] {
        app.transcript.pin();
        app.handle_key(press(KeyCode::Up, modifier), &committer)
            .await;
        assert!(
            !app.transcript.is_pinned(),
            "{modifier:?}+Up should jump to previous turn anchor"
        );
        app.handle_key(press(KeyCode::Down, modifier), &committer)
            .await;
        assert!(
            app.transcript.is_pinned(),
            "{modifier:?}+Down from the last anchor should re-pin to newest output"
        );
    }
}

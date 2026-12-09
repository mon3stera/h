//! Agent events reaching the view, and the screen's overall layout.

use crate::ui::RenderUnit;

use super::*;

#[tokio::test]
async fn a_finished_turn_leaves_a_summary_in_the_transcript() {
    let (mut app, mut terminal) = app_with_size(40, 10);

    app.handle_agent_event(AgentViewEvent::TurnStart);
    app.handle_agent_event(AgentViewEvent::TokenUsage {
        context: Some(2_400),
        turn: Some(5_500),
    });
    app.handle_agent_event(AgentViewEvent::TurnFinished {
        completed: true,
        error: None,
    });

    assert!(
        drawn(&mut app, &mut terminal)
            .iter()
            .any(|row| row.starts_with("❃ Done for") && row.contains("↓ 5.5K")),
        "the record of the wait should outlive the spinner"
    );
}

#[tokio::test]
async fn a_failed_turn_is_not_summarised() {
    let (mut app, mut terminal) = app_with_size(40, 10);

    app.handle_agent_event(AgentViewEvent::TurnStart);
    app.handle_agent_event(AgentViewEvent::TurnFinished {
        completed: false,
        error: None,
    });

    assert!(
        !drawn(&mut app, &mut terminal)
            .iter()
            .any(|row| row.contains("Done for")),
        "a turn that failed already said why"
    );
}

#[tokio::test]
async fn a_tool_call_does_not_restart_the_clock() {
    let (mut app, _) = app_with_size(40, 10);

    app.handle_agent_event(AgentViewEvent::TurnStart);
    let started = app.started;

    // A tool round ends with `Completed`, and the next request follows inside
    // the same turn.
    app.handle_agent_event(AgentViewEvent::Completed);
    app.handle_agent_event(AgentViewEvent::TextDelta("more".to_owned()));

    assert_eq!(
        app.started, started,
        "the clock spans the whole turn, not one provider request"
    );
}

#[test]
fn the_conversation_and_the_prompt_box_share_the_screen() {
    let (mut app, mut terminal) = app_with_size(40, 8);
    app.state.units.push(RenderUnit::Prompt("asked".to_owned()));
    app.state.revision += 1;

    let rows = drawn(&mut app, &mut terminal);

    assert!(rows.iter().any(|row| row.contains("❯ asked")), "{rows:?}");
    assert!(
        rows.iter().any(|row| row.contains("─")),
        "the prompt box keeps its rules: {rows:?}"
    );
}

#[test]
fn a_long_input_wraps_inside_a_taller_prompt_box() {
    let (mut app, mut terminal) = app_with_size(12, 8);

    for character in "abcdefghijk".chars() {
        app.input
            .handle_key(press(KeyCode::Char(character), KeyModifiers::NONE));
    }

    let rows = drawn(&mut app, &mut terminal);

    assert!(
        rows.windows(2).any(|rows| rows == ["❯ abcdefghi", "  jk"]),
        "the whole logical line should remain visible: {rows:?}"
    );
}

#[tokio::test]
async fn an_agent_event_reaches_the_view() {
    let (mut app, mut terminal) = app_with_size(40, 10);

    app.handle_agent_event(AgentViewEvent::TextDelta("streamed".to_owned()));
    app.handle_agent_event(AgentViewEvent::Completed);

    assert!(
        drawn(&mut app, &mut terminal)
            .iter()
            .any(|row| row.contains("streamed"))
    );
}

#[test]
fn ready_agent_events_are_folded_before_the_next_draw() {
    let mut app = App::default();
    let (tx, mut rx) = mpsc::unbounded_channel();

    tx.send(AgentViewEvent::TextDelta(" second".to_owned()))
        .unwrap();
    tx.send(AgentViewEvent::TokenUsage {
        context: Some(12_000),
        turn: Some(800),
    })
    .unwrap();

    app.handle_ready_events(AgentViewEvent::TextDelta("first".to_owned()), &mut rx);

    assert!(matches!(
        app.state.units.as_slice(),
        [RenderUnit::Text(text)] if text == "first second"
    ));
    assert_eq!(app.state.context_tokens, Some(12_000));
    assert_eq!(app.state.revision, 2);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn context_sidebar_toggles_and_shows_estimated_shares() {
    use h_core::event::ContextBreakdown;

    let (mut app, mut terminal) = app_with_size(100, 16);
    let (tx, mut rx) = mpsc::channel(1);
    app.handle_agent_event(AgentViewEvent::ContextBreakdown(Some(ContextBreakdown {
        system_prompt: 500,
        memory: 100,
        compartments: 150,
        provider_compaction: 50,
        conversation: 100,
        tool_history: 0,
        tools_and_framing: 100,
    })));
    assert!(
        !drawn(&mut app, &mut terminal)
            .iter()
            .any(|row| row.contains("System Prompt"))
    );

    let toggle = press(KeyCode::Char('g'), KeyModifiers::CONTROL);
    app.handle_key(toggle, &tx).await;
    let rows = drawn(&mut app, &mut terminal);
    for (category, share) in [
        ("System Prompt", "50.0%"),
        ("Memory", "10.0%"),
        ("Compartments", "15.0%"),
        ("Compacted history", "5.0%"),
    ] {
        assert!(
            rows.iter()
                .any(|row| row.contains(category) && row.ends_with(share)),
            "{rows:?}"
        );
    }
    assert_eq!(
        app.state.revision, 0,
        "a status update does not rebuild the transcript"
    );
    assert!(
        rx.try_recv().is_err(),
        "the toggle does not submit a command"
    );

    app.handle_agent_event(AgentViewEvent::SessionStarted);
    assert!(
        drawn(&mut app, &mut terminal)
            .iter()
            .any(|row| row.contains("No context estimate yet"))
    );
    app.handle_key(toggle, &tx).await;
    assert!(
        drawn(&mut app, &mut terminal)
            .iter()
            .any(|row| row.contains("Ctrl+G Context"))
    );
}

#[test]
fn context_sidebar_collapses_on_small_terminals_without_changing_the_preference() {
    use ratatui::layout::Rect;

    let (mut app, mut terminal) = app_with_size(99, 24);
    app.show_sidebar = true;
    assert!(
        !drawn(&mut app, &mut terminal)
            .iter()
            .any(|row| row.contains("No context estimate yet"))
    );
    assert!(app.split_sidebar(Rect::new(0, 0, 100, 15)).1.is_none());
    assert!(app.split_sidebar(Rect::new(0, 0, 100, 16)).1.is_some());
}

#[tokio::test]
async fn fork_preserves_transcript_and_resets_session_status() {
    use h_core::{command::Command, event::AgentCommand};

    let (mut app, mut terminal) = app_with_size(100, 20);
    app.handle_agent_event(AgentViewEvent::Prompt("earlier question".into()));
    app.state.session_input_tokens = 900;
    app.state.session_cached_tokens = 800;
    let (tx, mut rx) = mpsc::channel(1);

    app.handle_paste("/fork");
    app.handle_key(press(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .await;
    assert!(matches!(rx.try_recv(), Ok(AgentCommand::Run(Command::Fork))));
    assert_eq!(app.pending_command, Some(Command::Fork));

    app.handle_agent_event(AgentViewEvent::SessionForked {
        parent_id: "parent-session".into(),
        session_id: "child-session".into(),
    });
    app.handle_agent_event(AgentViewEvent::CommandFinished(Command::Fork));
    let rows = drawn(&mut app, &mut terminal);
    assert!(rows.iter().any(|row| row.contains("earlier question")));
    assert!(
        rows.iter()
            .any(|row| row.contains("Forked session: child-session"))
    );
    assert!(
        rows.iter()
            .any(|row| row.contains("h --resume parent-session"))
    );
    assert_eq!(app.state.session_input_tokens, 0);
    assert_eq!(app.state.session_cached_tokens, 0);
    assert_eq!(app.pending_command, None);
}

use h_core::event::AgentCommand;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

use super::*;

#[tokio::test]
async fn side_tab_is_read_only_and_streams_even_when_hidden() {
    let (mut app, mut terminal) = app_with_size(80, 16);
    let (tx, mut rx) = mpsc::channel(4);
    app.handle_agent_event(AgentViewEvent::Prompt("main prompt".into()));
    app.input.seed(["main prompt".into()]);
    app.handle_paste("/btw side question");
    app.handle_key(press(KeyCode::Enter, KeyModifiers::ALT), &tx)
        .await;
    let Ok(AgentCommand::Btw { question, updates }) = rx.try_recv() else {
        panic!("expected a side request")
    };
    assert_eq!(question, "side question");
    let rows = drawn(&mut app, &mut terminal);
    assert!(rows[0].is_empty());
    assert_eq!(rows[1], "   Main   BTW 1");
    assert!(rows[2].is_empty());
    assert_eq!(rows[3], "  ❯ side question");
    assert!(rows.iter().any(|row| row.contains("Read-only")));
    assert!(!rows.iter().any(|row| row.contains("main prompt")));

    app.handle_paste("do not submit");
    app.handle_key(press(KeyCode::Char('x'), KeyModifiers::NONE), &tx)
        .await;
    app.handle_key(press(KeyCode::Enter, KeyModifiers::ALT), &tx)
        .await;
    assert!(rx.try_recv().is_err());
    app.handle_key(press(KeyCode::Esc, KeyModifiers::NONE), &tx)
        .await;
    assert!(app.tabs.is_main());
    assert!(!updates.is_closed());
    assert!(
        rx.try_recv().is_err(),
        "Esc in a side tab must not cancel Main"
    );
    assert!(app.input.text().is_empty());
    app.handle_key(press(KeyCode::Up, KeyModifiers::NONE), &tx)
        .await;
    assert_eq!(
        app.input.text(),
        "main prompt",
        "side questions must not enter recall"
    );
    app.input.replace("unsent main draft");

    for event in [
        AgentViewEvent::TurnStart,
        AgentViewEvent::TextDelta("streamed answer".into()),
        AgentViewEvent::Completed,
        AgentViewEvent::TurnFinished {
            completed: true,
            error: None,
        },
    ] {
        updates.send(event).await.unwrap();
    }
    drop(updates);
    let (index, event) = app.tabs.next_update().await;
    app.tabs.apply_updates(index, event);
    let main = drawn(&mut app, &mut terminal);
    assert!(main.iter().any(|row| row.contains("unsent main draft")));
    assert!(!main.iter().any(|row| row.contains("streamed answer")));

    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 11,
        row: 1,
        modifiers: KeyModifiers::NONE,
    });
    let rows = drawn(&mut app, &mut terminal);
    assert!(rows.iter().any(|row| row.contains("streamed answer")));
    assert!(rows.iter().any(|row| row.contains("Read-only · done")));
    app.handle_key(press(KeyCode::Char('w'), KeyModifiers::CONTROL), &tx)
        .await;
    assert!(app.tabs.is_main());
    assert!(!app.tabs.has_side_tabs());
    assert_eq!(app.input.text(), "unsent main draft");
}

#[tokio::test]
async fn answers_are_routed_to_their_own_tabs_and_closing_one_stops_only_that_one() {
    let (mut app, mut terminal) = app_with_size(60, 12);
    let (tx, mut rx) = mpsc::channel(3);
    let mut streams = Vec::new();
    for question in ["first question", "second question"] {
        app.handle_paste(&format!("/btw {question}"));
        app.handle_key(press(KeyCode::Enter, KeyModifiers::ALT), &tx)
            .await;
        let Ok(AgentCommand::Btw { updates, .. }) = rx.try_recv() else {
            panic!("expected a side request")
        };
        streams.push(updates);
        app.handle_key(press(KeyCode::Esc, KeyModifiers::NONE), &tx)
            .await;
    }
    streams[1]
        .send(AgentViewEvent::TextDelta("second answer".into()))
        .await
        .unwrap();
    let (index, event) = app.tabs.next_update().await;
    app.tabs.apply_updates(index, event);

    let next = press(KeyCode::Char('t'), KeyModifiers::CONTROL);
    app.handle_key(next, &tx).await;
    let rows = drawn(&mut app, &mut terminal);
    assert!(rows.iter().any(|row| row.contains("first question")));
    assert!(!rows.iter().any(|row| row.contains("second answer")));
    app.handle_key(next, &tx).await;
    let rows = drawn(&mut app, &mut terminal);
    assert!(rows.iter().any(|row| row.contains("second question")));
    assert!(rows.iter().any(|row| row.contains("second answer")));
    app.handle_key(press(KeyCode::Char('w'), KeyModifiers::CONTROL), &tx)
        .await;
    assert!(!streams[0].is_closed());
    assert!(streams[1].is_closed());
}

#[tokio::test]
async fn btw_animates_while_running_and_stops_on_completion() {
    let (mut app, mut terminal) = app_with_size(60, 12);
    let (updates, receiver) = mpsc::channel(4);
    app.tabs
        .open_btw("side question".into(), receiver, Transcript::default());
    let waiting = drawn(&mut app, &mut terminal);
    assert!(
        waiting
            .iter()
            .any(|row| row.contains("waiting for the main turn"))
    );
    assert!(!waiting.iter().any(|row| row.contains("h-ing...")));

    updates.send(AgentViewEvent::TurnStart).await.unwrap();
    let (index, event) = app.tabs.next_update().await;
    app.tabs.apply_updates(index, event);
    let running = drawn(&mut app, &mut terminal);
    assert!(running.iter().any(|row| row.starts_with("  ◜ h-ing...")));
    assert!(!running.iter().any(|row| row.contains("Esc to cancel")));
    app.advance_spinner();
    let running = drawn(&mut app, &mut terminal);
    assert!(running.iter().any(|row| row.starts_with("  ◝ h-ing...")));

    updates
        .send(AgentViewEvent::TurnFinished {
            completed: true,
            error: None,
        })
        .await
        .unwrap();
    let (index, event) = app.tabs.next_update().await;
    app.tabs.apply_updates(index, event);
    let done = drawn(&mut app, &mut terminal);
    assert!(!done.iter().any(|row| row.contains("h-ing...")));
    assert!(done.iter().any(|row| row.contains("Read-only · done")));

    let (updates, receiver) = mpsc::channel(4);
    app.tabs
        .open_btw("another question".into(), receiver, Transcript::default());
    updates.send(AgentViewEvent::TurnStart).await.unwrap();
    let (index, event) = app.tabs.next_update().await;
    app.tabs.apply_updates(index, event);
    let running = drawn(&mut app, &mut terminal);
    assert!(running.iter().any(|row| row.contains("Thinking...")));
}

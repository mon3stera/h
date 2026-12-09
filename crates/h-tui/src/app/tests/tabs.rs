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

#[tokio::test]
async fn clicking_a_running_subagent_opens_an_independent_interactive_tab() {
    use std::{sync::Arc, time::Duration};

    use h_core::{
        context::Message,
        event::{CompletedReason, ModelSignal, SubagentRunState},
        model::{LlmService, Model, ModelEventStream, ModelLlmRuntime},
        plugin::PromptSink,
        tool::{ToolDefinition, ToolSink},
    };
    use h_subagent::{SubagentManagerService, SubagentPlugin, manager::SpawnSpec};
    use tokio::sync::Semaphore;

    #[derive(Clone)]
    struct TestModel(Arc<Semaphore>);

    #[chorda::async_trait]
    impl Model for TestModel {
        fn name(&self) -> &str {
            "test-model"
        }
        fn thinking_effort(&self) -> Option<&str> {
            None
        }
        fn define_tools(&mut self, _: Vec<ToolDefinition>) -> anyhow::Result<()> {
            Ok(())
        }
        fn without_builtin_tools(&self) -> anyhow::Result<Option<Box<dyn Model>>> {
            Ok(Some(Box::new(self.clone())))
        }
        async fn stream(&self, input: &[Message]) -> anyhow::Result<ModelEventStream> {
            self.0.acquire().await?.forget();
            let history = input
                .iter()
                .filter_map(|message| match message {
                    Message::User(input) => Some(input.text()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" + ");
            let answer = format!("Echo: {history}");
            Ok(Box::pin(futures::stream::iter([
                Ok(ModelSignal::TextDelta(answer)),
                Ok(ModelSignal::Completed {
                    reason: CompletedReason::Final,
                    usage: None,
                }),
            ])))
        }
    }

    let gate = Arc::new(Semaphore::new(0));
    let kernel = chorda::Kernel::new();
    let root = kernel.root_ctx();
    root.provide(Arc::new(ToolSink::new())).await;
    root.provide(Arc::new(PromptSink::new())).await;
    root.provide(Arc::new(LlmService(Arc::new(ModelLlmRuntime::new(
        TestModel(gate.clone()),
    )))))
    .await;
    root.register(SubagentPlugin).wait_ready().await.unwrap();
    let manager = root.get::<SubagentManagerService>().unwrap().0.clone();
    let child = manager
        .spawn(SpawnSpec {
            name: "Reviewer".into(),
            prompt: "initial review".into(),
            tools: Some(vec![]),
            model: None,
            reasoning_effort: None,
            max_requests: None,
        })
        .unwrap();
    let (mut app, mut terminal) = app_with_size(100, 22);
    let (tx, mut main_commands) = mpsc::channel(4);
    app.subagents = Some(manager.clone());
    app.handle_agent_event(AgentViewEvent::Subagents(manager.current_views()));
    app.input.replace("main draft");
    assert!(!app.tabs.has_side_tabs());

    fn click_status(app: &mut App, terminal: &mut Terminal<TestBackend>) {
        let rows = drawn(app, terminal);
        let row = rows
            .iter()
            .position(|row| row.contains("click to open"))
            .unwrap();
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: row as u16,
            modifiers: KeyModifiers::NONE,
        });
        assert!(!app.tabs.is_main());
    }

    async fn apply_through_turn_end(app: &mut App) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !app.tabs.active().unwrap().can_submit() {
                let (index, event) = app.tabs.next_update().await;
                app.tabs.apply_updates(index, event);
            }
        })
        .await
        .unwrap();
    }

    click_status(&mut app, &mut terminal);
    let rows = drawn(&mut app, &mut terminal);
    assert!(rows.iter().any(|row| row.contains("initial review")));
    assert!(rows.iter().any(|row| row.contains("Subagent")));
    assert!(!rows.iter().any(|row| row.contains("main draft")));
    app.handle_paste("follow-up");
    let submit = press(KeyCode::Enter, KeyModifiers::ALT);
    app.handle_key(submit, &tx).await;
    assert_eq!(
        app.tabs
            .active()
            .unwrap()
            .subagent
            .as_ref()
            .unwrap()
            .input
            .text(),
        "follow-up"
    );
    assert!(main_commands.try_recv().is_err());

    app.handle_key(press(KeyCode::Esc, KeyModifiers::NONE), &tx)
        .await;
    click_status(&mut app, &mut terminal);
    assert_eq!(
        app.tabs
            .active()
            .unwrap()
            .subagent
            .as_ref()
            .unwrap()
            .input
            .text(),
        "follow-up"
    );
    gate.add_permits(1);
    apply_through_turn_end(&mut app).await;
    let rows = drawn(&mut app, &mut terminal);
    assert!(rows.iter().any(|row| row.contains("Echo: initial review")));
    assert!(manager.drain_notification_block().is_some());
    app.handle_key(submit, &tx).await;
    assert_eq!(
        manager.status(Some(&child.id)).unwrap()[0].state,
        SubagentRunState::Running
    );
    assert!(main_commands.try_recv().is_err());

    app.handle_key(press(KeyCode::Char('w'), KeyModifiers::CONTROL), &tx)
        .await;
    assert!(
        !app.tabs.has_side_tabs(),
        "clicking the row twice did not duplicate the tab"
    );
    assert_eq!(app.input.text(), "main draft");
    assert_eq!(
        manager.status(Some(&child.id)).unwrap()[0].state,
        SubagentRunState::Running
    );
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(2), async {
        while manager.status(Some(&child.id)).unwrap()[0].state == SubagentRunState::Running {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(manager.drain_notification_block().is_none());
    app.handle_agent_event(AgentViewEvent::Subagents(manager.current_views()));
    click_status(&mut app, &mut terminal);
    let rows = drawn(&mut app, &mut terminal);
    assert!(
        rows.iter()
            .any(|row| row.contains("Echo: initial review + follow-up"))
    );

    manager.kill(&child.id).unwrap();
    let (index, event) = app.tabs.next_update().await;
    assert!(event.is_none());
    app.tabs.apply_updates(index, event);
    assert!(!app.tabs.active().unwrap().can_submit());
    assert!(
        drawn(&mut app, &mut terminal)
            .iter()
            .any(|row| row.contains("no longer available"))
    );
    app.handle_agent_event(AgentViewEvent::SessionStarted);
    assert!(app.tabs.is_main());
    assert!(!app.tabs.has_side_tabs());
    kernel.dispose().await;
}

//! Tests for the long-lived command loop and startup.

use super::*;

#[tokio::test]
async fn command_loop_executes_a_prompt_to_completion() {
    let archive = TempArchive::new();
    let mut agent = Agent::new(SignalProvider::new(
        [vec![
            ModelSignal::TextDelta("hello".to_owned()),
            completed(CompletedReason::Final),
        ]],
        text_bytes,
    ));
    agent.with_archive_dir(&archive.path);
    let (archive_path, session_id) = (archive.path.clone(), agent.context.id());
    let mut events = agent.subscribe_view();
    let (commands, receiver) = tokio::sync::mpsc::channel(1);

    let run = agent.run(receiver);
    let drive = async move {
        commands
            .send(AgentCommand::Prompt("say hello".into()))
            .await
            .unwrap();

        assert!(receive_turn_finished(&mut events).await);
        assert!(archive_path.join(format!("{session_id}.archive")).is_file());
        drop(commands);
    };

    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(run, drive);
    })
    .await
    .expect("the command loop should finish after its sender closes");

    let saved = Context::resume_in(&archive.path, &agent.context.id())
        .await
        .unwrap();

    assert!(matches!(
        saved.histories(),
        [Message::User(prompt), Message::Assistant(answer)]
            if prompt.text() == "say hello" && answer == "hello"
    ));
}

#[tokio::test]
async fn command_loop_preserves_queued_prompt_order() {
    let archive = TempArchive::new();
    let mut agent = Agent::new(SignalProvider::new(
        [
            vec![
                ModelSignal::TextDelta("first answer".to_owned()),
                completed(CompletedReason::Final),
            ],
            vec![
                ModelSignal::TextDelta("second answer".to_owned()),
                completed(CompletedReason::Final),
            ],
        ],
        text_bytes,
    ));
    agent.with_archive_dir(&archive.path);
    let mut events = agent.subscribe_view();
    let (commands, receiver) = tokio::sync::mpsc::channel(2);

    let run = agent.run(receiver);
    let drive = async move {
        commands
            .send(AgentCommand::Prompt("first prompt".into()))
            .await
            .unwrap();
        commands
            .send(AgentCommand::Prompt("second prompt".into()))
            .await
            .unwrap();

        assert!(receive_turn_finished(&mut events).await);
        assert!(receive_turn_finished(&mut events).await);
        drop(commands);
    };

    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(run, drive);
    })
    .await
    .expect("queued prompts should both finish");

    assert!(matches!(
        agent.context.histories(),
        [
            Message::User(first_prompt),
            Message::Assistant(first_answer),
            Message::User(second_prompt),
            Message::Assistant(second_answer),
        ] if first_prompt.text() == "first prompt"
            && first_answer == "first answer"
            && second_prompt.text() == "second prompt"
            && second_answer == "second answer"
    ));
}

#[tokio::test]
async fn command_loop_cancels_the_active_turn() {
    let archive = TempArchive::new();
    let (polled, dropped) = (Arc::new(Notify::new()), Arc::new(AtomicBool::new(false)));
    let mut agent = Agent::new(PendingStreamProvider {
        polled: polled.clone(),
        dropped: dropped.clone(),
    });
    agent.with_archive_dir(&archive.path);
    let mut events = agent.subscribe_view();
    let (commands, receiver) = tokio::sync::mpsc::channel(1);

    let run = agent.run(receiver);
    let drive = async move {
        commands
            .send(AgentCommand::Prompt("wait forever".into()))
            .await
            .unwrap();
        polled.notified().await;

        commands.send(AgentCommand::Cancel).await.unwrap();

        assert!(!receive_turn_finished(&mut events).await);
        drop(commands);
    };

    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(run, drive);
    })
    .await
    .expect("cancellation should stop the active turn");

    let saved = Context::resume_in(&archive.path, &agent.context.id())
        .await
        .unwrap();

    assert!(dropped.load(Ordering::SeqCst));
    assert_eq!(saved.prompts(), ["wait forever"]);
}

#[tokio::test]
async fn closing_the_command_channel_cancels_the_active_turn() {
    let archive = TempArchive::new();
    let (polled, dropped) = (Arc::new(Notify::new()), Arc::new(AtomicBool::new(false)));
    let mut agent = Agent::new(PendingStreamProvider {
        polled: polled.clone(),
        dropped: dropped.clone(),
    });
    agent.with_archive_dir(&archive.path);
    let mut events = agent.subscribe_view();
    let (commands, receiver) = tokio::sync::mpsc::channel(1);

    let run = agent.run(receiver);
    let drive = async move {
        commands
            .send(AgentCommand::Prompt("wait forever".into()))
            .await
            .unwrap();
        polled.notified().await;

        drop(commands);

        assert!(!receive_turn_finished(&mut events).await);
    };

    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(run, drive);
    })
    .await
    .expect("closing the command channel should stop the worker");

    let saved = Context::resume_in(&archive.path, &agent.context.id())
        .await
        .unwrap();

    assert!(dropped.load(Ordering::SeqCst));
    assert_eq!(saved.prompts(), ["wait forever"]);
}

#[tokio::test(start_paused = true)]
async fn command_loop_archives_a_turn_that_ends_with_an_error() {
    let archive = TempArchive::new();
    let mut agent = Agent::new(FlakyProvider::new(
        FailurePoint::Open,
        STREAM_MAX_ATTEMPTS as usize,
    ));
    agent.with_archive_dir(&archive.path);
    let (archive_path, session_id) = (archive.path.clone(), agent.context.id());
    let mut events = agent.subscribe_view();
    let (commands, receiver) = tokio::sync::mpsc::channel(1);

    let run = agent.run(receiver);
    let drive = async move {
        commands
            .send(AgentCommand::Prompt("save this prompt".into()))
            .await
            .unwrap();

        assert!(!receive_turn_finished(&mut events).await);
        assert!(archive_path.join(format!("{session_id}.archive")).is_file());
        drop(commands);
    };

    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(run, drive);
    })
    .await
    .expect("a failed turn should still reach its archive boundary");

    let saved = Context::resume_in(&archive.path, &agent.context.id())
        .await
        .unwrap();

    assert_eq!(saved.prompts(), ["save this prompt"]);
}

#[test]
fn initialize_broadcasts_startup_to_existing_view_subscriber() {
    let mut agent = Agent::new(TestProvider);
    let mut receiver = agent.subscribe_view();

    agent.initialize().unwrap();

    assert!(matches!(
        receiver.try_recv().unwrap(),
        AgentViewEvent::Startup {
            model,
            thinking_effort: Some(thinking_effort),
        } if model == "test-model" && thinking_effort == "high"
    ));
}

#[tokio::test]
async fn effort_command_updates_provider_and_broadcasts_startup() {
    use parking_lot::Mutex;

    use crate::{command::Command, config::ReasoningEffort};

    struct MutableEffortProvider {
        effort: Mutex<ReasoningEffort>,
    }

    #[async_trait::async_trait]
    impl Model for MutableEffortProvider {
        fn name(&self) -> &str {
            "test-model"
        }

        fn thinking_effort(&self) -> Option<&str> {
            Some(self.effort.lock().as_str())
        }

        fn set_thinking_effort(&self, effort: ReasoningEffort) -> anyhow::Result<()> {
            *self.effort.lock() = effort;
            Ok(())
        }

        fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
            Ok(())
        }

        async fn stream(&self, _input: &[Message]) -> anyhow::Result<ModelEventStream> {
            Ok(stream::empty().boxed())
        }
    }

    let mut agent = Agent::new(MutableEffortProvider {
        effort: Mutex::new(ReasoningEffort::Medium),
    });
    let mut receiver = agent.subscribe_view();

    agent
        .run_command(Command::Effort(ReasoningEffort::Xhigh))
        .await
        .unwrap();

    assert!(matches!(
        receiver.try_recv().unwrap(),
        AgentViewEvent::Startup {
            model,
            thinking_effort: Some(thinking_effort),
        } if model == "test-model" && thinking_effort == "xhigh"
    ));
    assert!(matches!(
        receiver.try_recv().unwrap(),
        AgentViewEvent::CommandFinished(Command::Effort(ReasoningEffort::Xhigh))
    ));
}

#[tokio::test]
async fn fork_drops_wakeups_queued_for_the_parent() {
    let archive = TempArchive::new();
    let mut agent = Agent::new(SignalProvider::new(
        [vec![completed(CompletedReason::Final)]],
        text_bytes,
    ));
    agent.with_archive_dir(&archive.path);
    agent.append_prompt("parent question".into());
    let parent_id = agent.session_id();
    let mut events = agent.subscribe_view();
    let (commands, receiver) = tokio::sync::mpsc::channel(3);
    commands
        .send(AgentCommand::Run(Command::Fork))
        .await
        .unwrap();
    commands
        .send(AgentCommand::SystemWakeup {
            session_id: parent_id,
            text: "late subagent result".into(),
        })
        .await
        .unwrap();
    commands
        .send(AgentCommand::Prompt("child question".into()))
        .await
        .unwrap();

    let drive = async move {
        assert!(receive_turn_finished(&mut events).await);
        drop(commands);
    };
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(agent.run(receiver), drive);
    })
    .await
    .unwrap();
    assert_eq!(agent.prompts(), ["parent question", "child question"]);
}

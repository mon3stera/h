use super::*;

#[derive(Clone, Default)]
struct SideProvider {
    side: bool,
    inputs: Arc<Mutex<Vec<Vec<Message>>>>,
    release: Arc<Notify>,
    dropped: Arc<Notify>,
    attempts_tool: bool,
}

struct NotifyOnDrop(Arc<Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[async_trait::async_trait]
impl Model for SideProvider {
    fn name(&self) -> &str {
        "side-test"
    }

    fn thinking_effort(&self) -> Option<&str> {
        None
    }

    fn define_tools(&mut self, _: Vec<ToolDefinition>) -> anyhow::Result<()> {
        assert!(!self.side, "the side job must not define tools");
        Ok(())
    }

    fn without_builtin_tools(&self) -> anyhow::Result<Option<Box<dyn Model>>> {
        Ok(Some(Box::new(Self {
            side: true,
            ..self.clone()
        })))
    }

    async fn stream(&self, input: &[Message]) -> anyhow::Result<ModelEventStream> {
        if !self.side {
            return Ok(stream::iter([Ok(completed(CompletedReason::Final))]).boxed());
        }
        self.inputs.lock().unwrap().push(input.to_vec());
        if self.attempts_tool {
            let call = ToolCall::new("side-1", "read_file", json!({}));
            return Ok(stream::iter([Ok(ModelSignal::ToolCallStarted(call))]).boxed());
        }
        let release = self.release.clone();
        let guard = NotifyOnDrop(self.dropped.clone());
        Ok(
            stream::iter([Ok(ModelSignal::TextDelta("side answer".into()))])
                .chain(stream::once(async move {
                    let _guard = guard;
                    release.notified().await;
                    Ok(completed_with_usage(123, 4))
                }))
                .boxed(),
        )
    }
}

#[tokio::test]
async fn btw_uses_the_settled_projection_and_leaves_main_free_to_continue() {
    let archive = TempArchive::new();
    let provider = SideProvider::default();
    let mut agent = Agent::new(provider.clone());
    agent
        .with_archive_dir(&archive.path)
        .with_system_prompt("system");
    agent.append_prompt("old question".into());
    agent
        .context
        .apply_compaction(Compaction::new(vec![0], None));
    let id = agent.session_id();
    let mut main = agent.subscribe_view();
    let (commands, receiver) = tokio::sync::mpsc::channel(4);
    let (updates, mut side) = tokio::sync::mpsc::channel(4);
    commands
        .send(AgentCommand::Btw {
            question: "side question".into(),
            updates,
        })
        .await
        .unwrap();

    let drive = async {
        assert!(matches!(side.recv().await, Some(AgentViewEvent::TurnStart)));
        assert!(
            matches!(side.recv().await, Some(AgentViewEvent::TextDelta(text)) if text == "side answer")
        );
        assert_eq!(std_fs::read_dir(&archive.path).unwrap().count(), 0);
        assert!(drain(&mut main).is_empty());

        commands
            .send(AgentCommand::Prompt("next main question".into()))
            .await
            .unwrap();
        assert!(
            receive_turn_finished(&mut main).await,
            "main runs before side completes"
        );
        provider.release.notify_one();
        assert!(matches!(side.recv().await, Some(AgentViewEvent::Completed)));
        assert!(matches!(
            side.recv().await,
            Some(AgentViewEvent::TurnFinished {
                completed: true,
                error: None
            })
        ));
        drop(commands);
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(agent.run(receiver), drive);
    })
    .await
    .unwrap();

    assert_eq!(agent.session_id(), id);
    assert_eq!(agent.prompts(), ["old question", "next main question"]);
    assert_eq!(agent.context.session_totals(), SessionTotals::default());
    let inputs = provider.inputs.lock().unwrap();
    assert!(
        matches!(inputs.as_slice(), [messages] if matches!(messages.as_slice(),
        [Message::System(system), Message::Compaction(_), Message::User(question)]
        if system == "system" && question.text().ends_with("\n\nside question")))
    );
    let persisted = std_fs::read_to_string(archive.path.join(format!("{id}.archive"))).unwrap();
    assert!(!persisted.contains("side question") && !persisted.contains("side answer"));
}

#[tokio::test]
async fn closing_a_side_view_drops_its_stream() {
    let provider = SideProvider::default();
    let agent = Agent::new(provider.clone());
    let (updates, mut side) = tokio::sync::mpsc::channel(4);
    let job = agent.btw_job("side question".into(), updates);
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(job, async {
            assert!(matches!(side.recv().await, Some(AgentViewEvent::TurnStart)));
            assert!(matches!(
                side.recv().await,
                Some(AgentViewEvent::TextDelta(_))
            ));
            drop(side);
            provider.dropped.notified().await;
        });
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn tool_signals_fail_the_side_answer_without_starting_another_request() {
    let provider = SideProvider {
        attempts_tool: true,
        ..SideProvider::default()
    };
    let agent = Agent::new(provider.clone());
    let (updates, mut side) = tokio::sync::mpsc::channel(4);
    agent.btw_job("side question".into(), updates).await;
    assert!(matches!(side.recv().await, Some(AgentViewEvent::TurnStart)));
    assert!(
        matches!(side.recv().await, Some(AgentViewEvent::TurnFinished { completed: false, error: Some(message) }) if message.contains("cannot call tools"))
    );
    assert!(side.recv().await.is_none());
    assert_eq!(provider.inputs.lock().unwrap().len(), 1);
}

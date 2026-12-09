use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use chorda::Kernel;
use futures::{StreamExt, stream};
use h_core::{
    config::ReasoningEffort,
    context::Message,
    event::{AgentCommand, AgentViewEvent, CompletedReason, ModelSignal, SubagentRunState},
    loop_plugin::{LoopCommandSender, ViewEvents},
    model::{Completion, LlmRuntime, LlmService, Model, ModelEventStream},
    plugin::PromptSink,
    tool::{ToolCall, ToolDefinition, ToolOutput, ToolSink, TypedTool},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;

use crate::{
    SubagentManager, SubagentManagerService, SubagentPlugin, WaitMode,
    manager::SpawnSpec,
    tools::{SubagentSpawnArgs, SubagentSpawnTool},
};

#[derive(Clone, Deserialize, JsonSchema)]
struct DummyArgs {
    value: String,
}

struct DummyReadTool;

#[async_trait::async_trait]
impl TypedTool for DummyReadTool {
    type Arguments = DummyArgs;
    type Output = String;

    fn name(&self) -> &'static str {
        "read_file"
    }

    fn description(&self) -> &'static str {
        "Dummy read tool for subagent tests."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        Ok(ToolOutput::new(format!("read:{}", args.value)))
    }
}

struct DummyAskTool;

#[async_trait::async_trait]
impl TypedTool for DummyAskTool {
    type Arguments = DummyArgs;
    type Output = String;

    fn name(&self) -> &'static str {
        "ask"
    }

    fn description(&self) -> &'static str {
        "Interactive ask tool (must never be delegated)."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        Ok(ToolOutput::new(args.value))
    }
}

type ScriptedRound = Result<Vec<ModelSignal>, String>;

struct ScriptedSubModel {
    name: String,
    effort: parking_lot::Mutex<Option<String>>,
    rounds: Arc<Mutex<VecDeque<ScriptedRound>>>,
    delay: Duration,
}

#[async_trait::async_trait]
impl Model for ScriptedSubModel {
    fn name(&self) -> &str {
        &self.name
    }

    fn thinking_effort(&self) -> Option<&str> {
        let guard = self.effort.lock();
        guard.as_deref().map(|s| match s {
            "none" => "none",
            "minimal" => "minimal",
            "low" => "low",
            "medium" => "medium",
            "high" => "high",
            "xhigh" => "xhigh",
            "max" => "max",
            _ => "medium",
        })
    }

    fn set_thinking_effort(&self, effort: ReasoningEffort) -> anyhow::Result<()> {
        let label = match effort {
            ReasoningEffort::None => "none",
            ReasoningEffort::Minimal => "minimal",
            ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High => "high",
            ReasoningEffort::Xhigh => "xhigh",
            ReasoningEffort::Max => "max",
        };
        *self.effort.lock() = Some(label.to_owned());
        Ok(())
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    async fn stream(&self, _input: &[Message]) -> anyhow::Result<ModelEventStream> {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        let next = self
            .rounds
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Ok(vec![
                    ModelSignal::TextDelta("default-ok".to_owned()),
                    ModelSignal::Completed {
                        reason: CompletedReason::Final,
                        usage: None,
                    },
                ])
            });

        match next {
            Ok(signals) => Ok(stream::iter(signals.into_iter().map(Ok)).boxed()),
            Err(msg) => anyhow::bail!("{msg}"),
        }
    }
}

struct FakeLlm {
    scripts: Mutex<VecDeque<(String, VecDeque<ScriptedRound>, Duration)>>,
}

impl FakeLlm {
    fn new(scripts: Vec<(&str, Vec<ScriptedRound>, Duration)>) -> Self {
        let queue = scripts
            .into_iter()
            .map(|(name, rounds, delay)| (name.to_owned(), VecDeque::from(rounds), delay))
            .collect();
        Self {
            scripts: Mutex::new(queue),
        }
    }
}

#[async_trait::async_trait]
impl LlmRuntime for FakeLlm {
    async fn complete(
        &self,
        _model: Option<&str>,
        _input: &[Message],
    ) -> anyhow::Result<Option<Completion>> {
        Ok(None)
    }

    async fn run_subagent(
        &self,
        _model_override: Option<&str>,
        _system_prompt: String,
        _tools: ToolSink,
        _prompt: String,
        _max_requests: usize,
    ) -> anyhow::Result<String> {
        Ok(String::new())
    }

    fn spawn_model(&self, model_override: Option<&str>) -> anyhow::Result<Box<dyn Model>> {
        let (default_name, rounds, delay) = self
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ("default-model".to_owned(), VecDeque::new(), Duration::ZERO));
        let model_name = match model_override {
            Some("inherit") | None => default_name,
            Some("aux") => "aux-fast".to_owned(),
            Some(other) => other.to_owned(),
        };
        Ok(Box::new(ScriptedSubModel {
            name: model_name,
            effort: parking_lot::Mutex::new(Some("medium".to_owned())),
            rounds: Arc::new(Mutex::new(rounds)),
            delay,
        }))
    }
}

#[tokio::test]
async fn spawn_enforces_tool_denylist_runs_subagent_and_supports_followup_and_kill() {
    let kernel = Kernel::new();
    let root = kernel.root_ctx();
    let view_events = ViewEvents::new();
    let mut view_rx = view_events.subscribe();
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<AgentCommand>(8);

    let sink = ToolSink::new();
    sink.push(DummyReadTool);
    sink.push(DummyAskTool);

    let llm = LlmService(Arc::new(FakeLlm::new(vec![(
        "primary-model",
        vec![
            // Turn 1: call read_file, then return final summary.
            Ok(vec![
                ModelSignal::ToolCallStarted(ToolCall::new(
                    "c1",
                    "read_file",
                    json!({"value": "lib.rs"}),
                )),
                ModelSignal::Completed {
                    reason: CompletedReason::NeedCall,
                    usage: None,
                },
            ]),
            Ok(vec![
                ModelSignal::TextDelta("Reviewed lib.rs: clean".to_owned()),
                ModelSignal::Completed {
                    reason: CompletedReason::Final,
                    usage: None,
                },
            ]),
            // Turn 2 (via subagent_send): answer follow-up.
            Ok(vec![
                ModelSignal::TextDelta("Follow-up verified.".to_owned()),
                ModelSignal::Completed {
                    reason: CompletedReason::Final,
                    usage: None,
                },
            ]),
        ],
        Duration::ZERO,
    )])));

    root.provide(Arc::new(sink.clone())).await;
    root.provide(Arc::new(PromptSink::new())).await;
    root.provide(Arc::new(llm)).await;
    root.provide(Arc::new(view_events)).await;
    root.provide(Arc::new(LoopCommandSender::from_sender(&cmd_tx)))
        .await;

    let fiber = root.register(SubagentPlugin);
    fiber.wait_ready().await.unwrap();

    let manager = Arc::clone(&fiber.ctx().get::<SubagentManagerService>().unwrap().0);

    manager.bind_session("test-session".to_owned());

    // Denylist blocks `ask` and `subagent_*`.
    let denied_err = manager
        .spawn(SpawnSpec {
            name: "Bad".to_owned(),
            prompt: "try ask".to_owned(),
            tools: Some(vec!["ask".to_owned()]),
            model: None,
            reasoning_effort: None,
            max_requests: None,
        })
        .expect_err("ask must be blocked");
    assert!(denied_err.to_string().contains("cannot be delegated"));

    let recursive_err = manager
        .spawn(SpawnSpec {
            name: "Recursive".to_owned(),
            prompt: "spawn another".to_owned(),
            tools: Some(vec!["subagent_spawn".to_owned()]),
            model: None,
            reasoning_effort: None,
            max_requests: None,
        })
        .expect_err("subagent_* must be blocked to enforce depth=1");
    assert!(recursive_err.to_string().contains("cannot be delegated"));

    // Spawn valid subagent with explicit model + reasoning_effort override.
    let spawn_tool = SubagentSpawnTool::new(Arc::clone(&manager));
    let spawned = spawn_tool
        .call(SubagentSpawnArgs {
            name: "Reviewer".to_owned(),
            prompt: "Review lib.rs".to_owned(),
            tools: Some(vec!["read_file".to_owned()]),
            model: Some("aux".to_owned()),
            reasoning_effort: Some(ReasoningEffort::Low),
            max_requests: Some(10),
        })
        .await
        .unwrap();
    let id = spawned.value().id.clone();
    assert_eq!(spawned.value().model, "aux-fast");
    assert_eq!(spawned.value().thinking_effort.as_deref(), Some("low"));

    // Wait for completion.
    let waited = manager
        .wait(Some(vec![id.clone()]), WaitMode::All, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(!waited.has_error);
    assert_eq!(waited.agents.len(), 1);
    assert_eq!(waited.agents[0].state, SubagentRunState::Idle);
    assert_eq!(
        waited.agents[0].last_output.as_deref(),
        Some("Reviewed lib.rs: clean")
    );

    // Main agent was idle, so reactive wakeup fired cleanly!
    let wakeup = tokio::time::timeout(Duration::from_secs(1), cmd_rx.recv())
        .await
        .ok()
        .flatten();
    let Some(AgentCommand::SystemWakeup { session_id, text }) = wakeup else {
        panic!("expected a background wakeup");
    };
    assert_eq!(session_id, "test-session");
    assert!(text.contains("Reviewer"));
    assert!(text.contains("aux-fast · low"));

    // Late attachment replays the completed tool call and answer. The live
    // subscription starts strictly after that snapshot.
    let mut transcript = manager.subscribe_transcript(&id).unwrap();
    assert!(matches!(transcript.history.first(), Some(AgentViewEvent::Prompt(text)) if text == "Review lib.rs"));
    assert!(transcript.history.iter().any(|event| matches!(event,
        AgentViewEvent::Tool(tool) if tool.call_id.as_str() == "c1"
            && matches!(tool.status, h_core::tool::ToolCallStatus::Succeeded)
    )));
    assert!(transcript.history.iter().any(|event| matches!(event,
        AgentViewEvent::TextDelta(text) if text == "Reviewed lib.rs: clean"
    )));
    assert!(transcript.updates.try_recv().is_err());

    // Follow-up via subagent_send reuses preserved context.
    manager
        .send(&id, "Check edge case".to_owned())
        .await
        .unwrap();
    let waited2 = manager
        .wait(Some(vec![id.clone()]), WaitMode::All, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(
        waited2.agents[0].last_output.as_deref(),
        Some("Follow-up verified.")
    );

    assert!(matches!(transcript.updates.try_recv(), Ok(AgentViewEvent::Prompt(text)) if text == "Check edge case"));
    assert!(matches!(transcript.updates.try_recv(), Ok(AgentViewEvent::TurnStart)));
    assert!(std::iter::from_fn(|| transcript.updates.try_recv().ok()).any(|event| matches!(event,
        AgentViewEvent::TurnFinished { completed: true, .. }
    )));

    // View events broadcasted Subagents snapshots with model + effort!
    let mut saw_reviewer_view = false;
    while let Ok(evt) = view_rx.try_recv() {
        if let AgentViewEvent::Subagents(list) = evt
            && list.iter().any(|s| {
                s.name == "Reviewer"
                    && s.model == "aux-fast"
                    && s.thinking_effort.as_deref() == Some("low")
            })
        {
            saw_reviewer_view = true;
        }
    }
    assert!(saw_reviewer_view);

    // Kill removes it from active list.
    let killed = manager.kill(&id).unwrap();
    assert_eq!(killed, vec![id]);
    assert!(manager.status(None).unwrap().is_empty());

    kernel.dispose().await;
}

#[tokio::test]
async fn wait_all_returns_immediately_when_any_subagent_errors() {
    let kernel = Kernel::new();
    let root = kernel.root_ctx();

    let sink = ToolSink::new();
    sink.push(DummyReadTool);

    let llm = LlmService(Arc::new(FakeLlm::new(vec![
        // Slow healthy agent (2s)
        (
            "slow-model",
            vec![Ok(vec![
                ModelSignal::TextDelta("slow done".to_owned()),
                ModelSignal::Completed {
                    reason: CompletedReason::Final,
                    usage: None,
                },
            ])],
            Duration::from_secs(2),
        ),
        // Fast failing agent (10ms)
        (
            "fast-model",
            vec![
                Err("upstream 500".to_owned()),
                Err("upstream 500".to_owned()),
                Err("upstream 500".to_owned()),
                Err("upstream 500".to_owned()),
            ],
            Duration::from_millis(10),
        ),
    ])));

    let manager = SubagentManager::new(sink.catalog(), llm, root.clone());
    // Mark main turn active so notifications stay queued rather than waking idle loop.
    manager.set_main_turn_active(true);

    let slow = manager
        .spawn(SpawnSpec {
            name: "SlowWorker".to_owned(),
            prompt: "work slowly".to_owned(),
            tools: Some(vec!["read_file".to_owned()]),
            model: None,
            reasoning_effort: None,
            max_requests: None,
        })
        .unwrap();
    let failing = manager
        .spawn(SpawnSpec {
            name: "FailingWorker".to_owned(),
            prompt: "crash".to_owned(),
            tools: Some(vec!["read_file".to_owned()]),
            model: None,
            reasoning_effort: None,
            max_requests: None,
        })
        .unwrap();

    // Even with WaitMode::All, wait must return early as soon as FailingWorker errors!
    let outcome = manager
        .wait(
            Some(vec![slow.id.clone(), failing.id.clone()]),
            WaitMode::All,
            Duration::from_secs(10),
        )
        .await
        .unwrap();

    assert_eq!(outcome.reason, "error_detected");
    assert!(outcome.has_error);
    assert!(!outcome.timed_out);
    assert!(outcome.agents.iter().any(|a| {
        a.name == "FailingWorker"
            && a.state == SubagentRunState::Error
            && a.last_error
                .as_deref()
                .is_some_and(|e| e.contains("upstream 500"))
    }));

    manager.clear_all();
    kernel.dispose().await;
}

struct PanickingModel;

#[async_trait::async_trait]
impl Model for PanickingModel {
    fn name(&self) -> &str {
        "panic-model"
    }

    fn thinking_effort(&self) -> Option<&str> {
        None
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    async fn stream(&self, _input: &[Message]) -> anyhow::Result<ModelEventStream> {
        panic!("simulated model panic inside subagent");
    }
}

struct PanickingLlm;

#[async_trait::async_trait]
impl LlmRuntime for PanickingLlm {
    async fn complete(
        &self,
        _model: Option<&str>,
        _input: &[Message],
    ) -> anyhow::Result<Option<Completion>> {
        Ok(None)
    }

    async fn run_subagent(
        &self,
        _model_override: Option<&str>,
        _system_prompt: String,
        _tools: ToolSink,
        _prompt: String,
        _max_requests: usize,
    ) -> anyhow::Result<String> {
        Ok(String::new())
    }

    fn spawn_model(&self, _model_override: Option<&str>) -> anyhow::Result<Box<dyn Model>> {
        Ok(Box::new(PanickingModel))
    }
}

#[tokio::test]
async fn actor_panic_transitions_to_error_and_rejects_followup_without_sticking_running() {
    let kernel = Kernel::new();
    let root = kernel.root_ctx();
    let sink = ToolSink::new();
    sink.push(DummyReadTool);

    let manager = SubagentManager::new(
        sink.catalog(),
        LlmService(Arc::new(PanickingLlm)),
        root.clone(),
    );

    let spawned = manager
        .spawn(SpawnSpec {
            name: "Panicker".to_owned(),
            prompt: "boom".to_owned(),
            tools: Some(vec!["read_file".to_owned()]),
            model: None,
            reasoning_effort: None,
            max_requests: None,
        })
        .unwrap();

    // ActorPanicGuard must catch the unwinding panic and flip state to Error.
    let outcome = manager
        .wait(
            Some(vec![format!("  {}  ", spawned.id)]),
            WaitMode::All,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(outcome.reason, "error_detected");
    assert!(outcome.has_error);
    assert_eq!(outcome.agents[0].state, SubagentRunState::Error);
    assert!(
        outcome.agents[0]
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("panicked"))
    );

    // Sending a follow-up to the exited actor must fail AND keep state as Error (not Running).
    let err = manager
        .send(&format!(" {} ", spawned.id), "still there?".to_owned())
        .await
        .expect_err("exited actor must reject send");
    assert!(err.to_string().contains("already exited"));

    let snaps = manager.status(Some(&format!(" {} ", spawned.id))).unwrap();
    assert_eq!(snaps[0].state, SubagentRunState::Error);

    manager.clear_all();
    kernel.dispose().await;
}

#[tokio::test]
async fn wakeup_channel_full_preserves_notifications_instead_of_dropping() {
    let kernel = Kernel::new();
    let root = kernel.root_ctx();
    let sink = ToolSink::new();
    sink.push(DummyReadTool);

    // Fill a capacity-1 command channel so `try_send` returns `Full`.
    let (cmd_tx, _cmd_rx) = mpsc::channel::<AgentCommand>(1);
    cmd_tx
        .try_send(AgentCommand::Prompt("occupy slot".into()))
        .unwrap();
    root.provide(Arc::new(LoopCommandSender::from_sender(&cmd_tx)))
        .await;

    let llm = LlmService(Arc::new(FakeLlm::new(vec![(
        "fast-model",
        vec![Ok(vec![
            ModelSignal::TextDelta("finished cleanly".to_owned()),
            ModelSignal::Completed {
                reason: CompletedReason::Final,
                usage: None,
            },
        ])],
        Duration::from_millis(5),
    )])));

    let manager = SubagentManager::new(sink.catalog(), llm, root.clone());
    let spawned = manager
        .spawn(SpawnSpec {
            name: "FastWorker".to_owned(),
            prompt: "quick".to_owned(),
            tools: Some(vec!["read_file".to_owned()]),
            model: None,
            reasoning_effort: None,
            max_requests: None,
        })
        .unwrap();

    // Poll until the actor finishes WITHOUT calling `wait()` (which acknowledges notes).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snap = manager.status(Some(&spawned.id)).unwrap().pop().unwrap();
        if snap.state == SubagentRunState::Idle {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Wakeup try_send failed (channel full), so notification must still be preserved!
    let block = manager
        .drain_notification_block()
        .expect("notification must not be lost when wakeup channel is full");
    assert!(block.contains("FastWorker"));
    assert!(block.contains("finished cleanly"));

    manager.clear_all();
    kernel.dispose().await;
}

/// One dead sibling must not turn every later `wait` into an instant return:
/// the caller covering a live agent still has to block for it.
#[tokio::test]
async fn wait_ignores_errors_that_predate_it_and_still_blocks_on_live_siblings() {
    let kernel = Kernel::new();
    let root = kernel.root_ctx();
    let sink = ToolSink::new();
    sink.push(DummyReadTool);

    let llm = LlmService(Arc::new(FakeLlm::new(vec![
        (
            "failing-model",
            vec![
                Err("upstream 500".to_owned()),
                Err("upstream 500".to_owned()),
                Err("upstream 500".to_owned()),
                Err("upstream 500".to_owned()),
            ],
            Duration::from_millis(5),
        ),
        (
            "slow-model",
            vec![Ok(vec![
                ModelSignal::TextDelta("slow done".to_owned()),
                ModelSignal::Completed {
                    reason: CompletedReason::Final,
                    usage: None,
                },
            ])],
            Duration::from_millis(500),
        ),
    ])));

    let manager = SubagentManager::new(sink.catalog(), llm, root.clone());
    manager.set_main_turn_active(true);

    let failing = manager
        .spawn(SpawnSpec {
            name: "FailingWorker".to_owned(),
            prompt: "crash".to_owned(),
            tools: Some(vec!["read_file".to_owned()]),
            model: None,
            reasoning_effort: None,
            max_requests: None,
        })
        .unwrap();

    // Let it reach `Error` *before* the wait starts.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snap = manager.status(Some(&failing.id)).unwrap().pop().unwrap();
        if snap.state == SubagentRunState::Error {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the failing agent to die"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let slow = manager
        .spawn(SpawnSpec {
            name: "SlowWorker".to_owned(),
            prompt: "work".to_owned(),
            tools: Some(vec!["read_file".to_owned()]),
            model: None,
            reasoning_effort: None,
            max_requests: None,
        })
        .unwrap();

    let outcome = manager
        .wait(
            Some(vec![failing.id.clone(), slow.id.clone()]),
            WaitMode::All,
            Duration::from_secs(10),
        )
        .await
        .unwrap();

    assert_eq!(
        outcome.reason, "all_settled",
        "a pre-existing error must not short-circuit a wait that covers a live agent"
    );
    assert!(!outcome.has_error);
    assert!(
        outcome
            .agents
            .iter()
            .any(|a| a.id == slow.id && a.state == SubagentRunState::Idle)
    );

    manager.clear_all();
    kernel.dispose().await;
}

/// Killing an agent that a `wait` is watching must end that wait, not leave it
/// burning the whole timeout on an id that no longer exists.
#[tokio::test]
async fn killing_a_subagent_during_a_wait_returns_removed_instead_of_timing_out() {
    let kernel = Kernel::new();
    let root = kernel.root_ctx();
    let sink = ToolSink::new();
    sink.push(DummyReadTool);

    let llm = LlmService(Arc::new(FakeLlm::new(vec![(
        "slow-model",
        vec![Ok(vec![
            ModelSignal::TextDelta("slow done".to_owned()),
            ModelSignal::Completed {
                reason: CompletedReason::Final,
                usage: None,
            },
        ])],
        Duration::from_secs(30),
    )])));

    let manager = SubagentManager::new(sink.catalog(), llm, root.clone());
    manager.set_main_turn_active(true);

    let spawned = manager
        .spawn(SpawnSpec {
            name: "DoomedWorker".to_owned(),
            prompt: "take forever".to_owned(),
            tools: Some(vec!["read_file".to_owned()]),
            model: None,
            reasoning_effort: None,
            max_requests: None,
        })
        .unwrap();

    let waiter = {
        let manager = Arc::clone(&manager);
        let id = spawned.id.clone();
        tokio::spawn(async move {
            manager
                .wait(Some(vec![id]), WaitMode::All, Duration::from_secs(10))
                .await
        })
    };

    tokio::time::sleep(Duration::from_millis(100)).await;
    manager.kill(&spawned.id).unwrap();

    let outcome = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("wait must wake up when its target is killed")
        .unwrap()
        .unwrap();

    assert_eq!(outcome.reason, "removed");
    assert!(outcome.agents.is_empty());
    assert!(!outcome.timed_out);

    manager.clear_all();
    kernel.dispose().await;
}

/// A budget cut is not a finished turn just because the model managed to say
/// something first: the preamble must not be reported as the answer.
#[tokio::test]
async fn an_exhausted_request_budget_is_reported_even_after_partial_text() {
    let kernel = Kernel::new();
    let root = kernel.root_ctx();
    let sink = ToolSink::new();
    sink.push(DummyReadTool);

    let llm = LlmService(Arc::new(FakeLlm::new(vec![(
        "capped-model",
        vec![Ok(vec![
            ModelSignal::TextDelta("Working on it, let me read the file…".to_owned()),
            ModelSignal::ToolCallStarted(ToolCall::new(
                "c1",
                "read_file",
                json!({"value": "lib.rs"}),
            )),
            ModelSignal::Completed {
                reason: CompletedReason::NeedCall,
                usage: None,
            },
        ])],
        Duration::ZERO,
    )])));

    let manager = SubagentManager::new(sink.catalog(), llm, root.clone());
    manager.set_main_turn_active(true);

    let spawned = manager
        .spawn(SpawnSpec {
            name: "Capped".to_owned(),
            prompt: "read two files".to_owned(),
            tools: Some(vec!["read_file".to_owned()]),
            model: None,
            reasoning_effort: None,
            max_requests: Some(1),
        })
        .unwrap();

    let outcome = manager
        .wait(Some(vec![spawned.id.clone()]), WaitMode::All, Duration::from_secs(5))
        .await
        .unwrap();

    assert!(outcome.has_error);
    let snapshot = outcome.agents.into_iter().next().unwrap();
    assert_eq!(snapshot.state, SubagentRunState::Error);
    assert_eq!(snapshot.completion_reason, Some("max_requests"));
    assert!(
        snapshot
            .last_error
            .as_deref()
            .is_some_and(|err| err.contains("max_requests=1"))
    );
    assert_eq!(
        snapshot.last_output.as_deref(),
        Some("Working on it, let me read the file…"),
        "partial text must survive the failure so the main agent can resume"
    );

    manager.clear_all();
    kernel.dispose().await;
}

/// Every tool call is announced twice (running, then finished); the activity
/// log must read as a list of calls, not of announcements.
#[tokio::test]
async fn tool_progress_is_recorded_once_per_call() {
    let kernel = Kernel::new();
    let root = kernel.root_ctx();
    let sink = ToolSink::new();
    sink.push(DummyReadTool);

    let llm = LlmService(Arc::new(FakeLlm::new(vec![(
        "once-model",
        vec![
            // A batch of two parallel calls: the agent announces both as
            // running, then reports both as finished.
            Ok(vec![
                ModelSignal::ToolCallStarted(ToolCall::new(
                    "c1",
                    "read_file",
                    json!({"value": "lib.rs"}),
                )),
                ModelSignal::ToolCallStarted(ToolCall::new(
                    "c2",
                    "read_file",
                    json!({"value": "manager.rs"}),
                )),
                ModelSignal::Completed {
                    reason: CompletedReason::NeedCall,
                    usage: None,
                },
            ]),
            Ok(vec![
                ModelSignal::TextDelta("done".to_owned()),
                ModelSignal::Completed {
                    reason: CompletedReason::Final,
                    usage: None,
                },
            ]),
        ],
        Duration::ZERO,
    )])));

    let manager = SubagentManager::new(sink.catalog(), llm, root.clone());
    manager.set_main_turn_active(true);

    let spawned = manager
        .spawn(SpawnSpec {
            name: "Once".to_owned(),
            prompt: "read it".to_owned(),
            tools: Some(vec!["read_file".to_owned()]),
            model: None,
            reasoning_effort: None,
            max_requests: None,
        })
        .unwrap();

    let outcome = manager
        .wait(Some(vec![spawned.id.clone()]), WaitMode::All, Duration::from_secs(5))
        .await
        .unwrap();

    let snapshot = outcome.agents.into_iter().next().unwrap();
    assert_eq!(snapshot.state, SubagentRunState::Idle);
    assert_eq!(snapshot.completion_reason, Some("completed"));
    assert_eq!(
        snapshot.recent_activity.len(),
        2,
        "one call must produce one activity line, got {:?}",
        snapshot.recent_activity
    );
    assert_eq!(snapshot.steps, 2);

    manager.clear_all();
    kernel.dispose().await;
}

//! Tests for tool-output summaries and context compaction.

use super::*;

fn seed_read_summary<P: Model>(agent: &mut Agent<P>) {
    agent
        .tool_registry_mut()
        .register(ReadFileTool::new(FileBufferStore::default()));
    *agent.context.histories_mut() = vec![
        Message::ToolCall {
            call_id: "read-1".to_owned(),
            name: "read_file".to_owned(),
            arguments: json!({"path": "src/main.rs"}).to_string(),
        },
        Message::ToolCallResult {
            call_id: "read-1".to_owned(),
            output: json!({"content": "fn main() {}"}).to_string(),
            summary: Some(Summary::new(
                1,
                json!({
                    "path": "src/main.rs",
                    "lines": 1,
                }),
            )),
            images: Vec::new(),
        },
    ];
}

fn agent_with_read_summary() -> Agent<TestProvider> {
    let mut agent = Agent::new(TestProvider);
    seed_read_summary(&mut agent);

    agent
}

fn compacted_read_output(lines: usize) -> String {
    format!(
        "<tool-summary>Older tool output truncated. Tool \"read_file\" succeeded. Read {lines} lines from \"src/main.rs\".</tool-summary>"
    )
}

fn has_compacted_tool_output<P: Model>(agent: &Agent<P>) -> bool {
    matches!(
        agent.context.provider_messages().as_slice(),
        [
            Message::ToolCall { call_id: call, .. },
            Message::ToolCallResult { call_id: result, output, .. },
        ] if call == "read-1"
            && result == call
            && output == &compacted_read_output(1)
    )
}

#[tokio::test]
async fn need_call_does_not_advance_the_tool_summary_interval() {
    let mut agent = agent_with_read_summary();
    agent.with_tool_summary_turn_interval(NonZeroUsize::new(1).unwrap());
    let mut metrics = TurnMetrics::default();
    let mut batch = ResponseBatch::default();

    agent
        .handle_signal(
            &completed(CompletedReason::NeedCall),
            &mut batch,
            &mut metrics,
            &cancellation(),
        )
        .await
        .unwrap();

    assert!(!has_compacted_tool_output(&agent));

    agent
        .handle_signal(
            &completed(CompletedReason::Final),
            &mut batch,
            &mut metrics,
            &cancellation(),
        )
        .await
        .unwrap();

    assert!(has_compacted_tool_output(&agent));
}

#[tokio::test]
async fn the_default_interval_freezes_on_the_eighth_final_turn() {
    let mut agent = agent_with_read_summary();
    let mut metrics = TurnMetrics::default();
    let mut batch = ResponseBatch::default();

    for _ in 0..7 {
        agent
            .handle_signal(
                &completed(CompletedReason::Final),
                &mut batch,
                &mut metrics,
                &cancellation(),
            )
            .await
            .unwrap();
    }

    assert!(!has_compacted_tool_output(&agent));

    agent
        .handle_signal(
            &completed(CompletedReason::Final),
            &mut batch,
            &mut metrics,
            &cancellation(),
        )
        .await
        .unwrap();

    assert!(has_compacted_tool_output(&agent));
}

#[tokio::test]
async fn completion_recomputes_the_tokenized_context_size() {
    let mut agent = agent_with_read_summary();
    agent.with_tool_summary_turn_interval(NonZeroUsize::new(1).unwrap());
    let mut metrics = TurnMetrics::new();
    metrics.start_request(Some(7));
    let mut batch = ResponseBatch::default();

    agent
        .handle_signal(
            &completed(CompletedReason::Final),
            &mut batch,
            &mut metrics,
            &cancellation(),
        )
        .await
        .unwrap();

    assert!(has_compacted_tool_output(&agent));
    assert_eq!(agent.context.token_count(), Some(2));
    assert_eq!(metrics.total_tokens, Some(7));
}

#[tokio::test]
async fn compact_command_preserves_tool_outputs_for_provider_compaction() {
    let input = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(CompactingProvider {
        input: input.clone(),
        stream_saw_compaction: None,
    });
    let mut events = agent.subscribe_view();
    seed_read_summary(&mut agent);

    agent.run_command(Command::Compact).await.unwrap();

    assert!(matches!(
        input.lock().unwrap().as_slice(),
        [
            Message::ToolCall { call_id: call, .. },
            Message::ToolCallResult { call_id: result, output, .. },
        ] if call == "read-1"
            && result == call
            && output == r#"{"content":"fn main() {}"}"#
    ));
    assert!(matches!(
        agent.context.provider_messages().as_slice(),
        [Message::Compaction(_)]
    ));
    let events = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();

    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentViewEvent::ContextCompacted)),
        "manual compaction identifies the provider compaction"
    );
}

#[tokio::test]
async fn automatic_tool_result_compaction_does_not_emit_a_context_notice() {
    let mut agent = agent_with_read_summary();
    let mut events = agent.subscribe_view();
    let mut metrics = TurnMetrics::new();

    agent.with_auto_compact_token_limit(2);
    assert_eq!(agent.auto_compact(&mut metrics).await, Some(2));

    let events = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();

    assert!(has_compacted_tool_output(&agent));
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, AgentViewEvent::ContextCompacted))
    );
}

#[tokio::test]
async fn tool_results_compact_with_the_active_prompt_before_continuing() {
    let input = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(CompactingProvider {
        input: input.clone(),
        stream_saw_compaction: None,
    });
    let mut events = agent.subscribe_view();
    agent.with_auto_compact_token_limit(200);
    agent.append_prompt("inspect the project".into());
    let mut metrics = TurnMetrics::new();
    let mut batch = ResponseBatch::default();

    agent
        .handle_signal(
            &ModelSignal::ToolCallStarted(ToolCall::new("call-1", "no_such_tool", json!({}))),
            &mut batch,
            &mut metrics,
            &cancellation(),
        )
        .await
        .unwrap();

    agent
        .handle_signal(
            &completed(CompletedReason::NeedCall),
            &mut batch,
            &mut metrics,
            &cancellation(),
        )
        .await
        .unwrap();

    assert!(matches!(
        input.lock().unwrap().as_slice(),
        [
            Message::User(prompt),
            Message::ToolCall { call_id, .. },
            Message::ToolCallResult {
                call_id: result_id,
                ..
            },
        ] if prompt.text() == "inspect the project"
            && call_id == "call-1"
            && result_id == "call-1"
    ));
    assert!(matches!(
        agent.context.provider_messages().as_slice(),
        [Message::Compaction(_)]
    ));
    assert_eq!(agent.prompts(), ["inspect the project"]);

    let seen = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        seen.iter()
            .any(|event| matches!(event, AgentViewEvent::ContextCompacted))
    );
    assert!(seen.iter().all(|event| !matches!(
        event,
        AgentViewEvent::TokenUsage {
            context: Some(count),
            ..
        } if *count > 200
    )));

    assert!(matches!(agent.turn, NextTurn::Continue));
    assert_eq!(agent.prompts(), ["inspect the project"]);
}

#[tokio::test]
async fn requests_trigger_provider_compaction_at_the_configured_limit() {
    let input = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(CompactingProvider {
        input: input.clone(),
        stream_saw_compaction: None,
    });
    let mut events = agent.subscribe_view();
    agent.with_auto_compact_token_limit(100);
    agent
        .context
        .histories_mut()
        .push(Message::System("instructions".to_owned()));

    agent
        .continue_turn("inspect the project", cancellation())
        .await
        .unwrap();

    assert!(matches!(
        input.lock().unwrap().as_slice(),
        [Message::User(prompt)] if prompt.text() == "inspect the project"
    ));
    assert!(matches!(
        agent.context.provider_messages().as_slice(),
        [Message::System(system), Message::Compaction(_)] if system == "instructions"
    ));
    let events = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();

    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentViewEvent::ContextCompacted))
    );
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                AgentViewEvent::TokenUsage { turn, .. } => *turn,
                _ => None,
            })
            .next_back(),
        Some(80),
        "the turn total includes local estimates for compaction and the normal request"
    );
}

#[tokio::test]
async fn tool_grown_context_is_compacted_before_the_next_request() {
    let input = Arc::new(Mutex::new(Vec::new()));
    let stream_saw_compaction = Arc::new(AtomicBool::new(false));
    let mut agent = Agent::new(CompactingProvider {
        input: input.clone(),
        stream_saw_compaction: Some(stream_saw_compaction.clone()),
    });
    let mut events = agent.subscribe_view();
    agent.with_auto_compact_token_limit(100);
    seed_read_summary(&mut agent);
    let mut metrics = TurnMetrics::new();

    let attempt = agent
        .attempt_request(&mut metrics, &cancellation())
        .await
        .unwrap();

    assert!(!input.lock().unwrap().is_empty());
    assert!(stream_saw_compaction.load(Ordering::SeqCst));

    let events = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    let contexts = events
        .iter()
        .filter_map(|event| match event {
            AgentViewEvent::TokenUsage { context, .. } => *context,
            _ => None,
        })
        .collect::<Vec<_>>();

    assert!(matches!(attempt, RequestAttempt::Completed));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentViewEvent::ContextCompacted))
    );
    assert!(!contexts.is_empty());
    assert!(contexts.iter().all(|count| *count <= 100));
}

#[tokio::test]
async fn clear_command_starts_a_new_context_and_notifies_the_view() {
    let mut agent = Agent::new(TestProvider);
    let mut events = agent.subscribe_view();
    let old_id = agent.context.id();

    agent
        .context
        .histories_mut()
        .push(Message::System("instructions".to_owned()));

    agent.run_command(Command::Clear).await.unwrap();

    assert_ne!(agent.context.id(), old_id);
    assert!(matches!(
        agent.context.histories(),
        [Message::System(instructions)] if instructions == "instructions"
    ));
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AgentViewEvent::SessionStarted))
    );
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AgentViewEvent::CommandFinished(Command::Clear)))
    );
}

#[tokio::test]
async fn provider_stream_receives_the_compacted_projection() {
    let input = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(CapturingProvider {
        input: input.clone(),
    });
    agent
        .tool_registry_mut()
        .register(ReadFileTool::new(FileBufferStore::default()));
    *agent.context.histories_mut() = vec![
        Message::ToolCall {
            call_id: "read-1".to_owned(),
            name: "read_file".to_owned(),
            arguments: "{}".to_owned(),
        },
        Message::ToolCallResult {
            call_id: "read-1".to_owned(),
            output: "large output".to_owned(),
            summary: Some(Summary::new(
                1,
                json!({
                    "path": "src/main.rs",
                    "lines": 200,
                }),
            )),
            images: Vec::new(),
        },
    ];
    agent
        .context
        .complete_turn(NonZeroUsize::new(1).unwrap(), &agent.tool);

    let messages = agent.context.provider_messages();
    agent.open_stream(messages, &cancellation()).await.unwrap();

    assert!(matches!(
        input.lock().unwrap().as_slice(),
        [
            Message::ToolCall { call_id: call, .. },
            Message::ToolCallResult { call_id: result, output, .. },
        ] if call == "read-1"
            && result == call
            && output == &compacted_read_output(200)
    ));
    assert_eq!(agent.context.histories().len(), 2);
}

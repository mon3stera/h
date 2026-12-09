//! Tests for replaying a conversation onto the view.

use super::*;
use crate::interaction::Bridge;

fn adopt_core_tools<P: Model>(agent: &mut Agent<P>) {
    let sink = crate::tool::ToolSink::new();
    crate::plugin::push_core_tools(&sink, Bridge::new().0).unwrap();
    agent.adopt_tools(&sink);
}

fn agent_with_histories(histories: Vec<Message>) -> Agent<TestProvider> {
    let mut agent = Agent::new(TestProvider);
    *agent.context.histories_mut() = histories;

    agent
}

/// The shape that filled archived sessions with blank replies: a tool call
/// with nothing said before or after it. Every boundary flushes the stream
/// buffer, and each empty flush used to become an assistant turn.
#[tokio::test]
async fn a_silent_tool_call_leaves_no_empty_assistant_turn() {
    let mut agent = Agent::new(TestProvider);
    adopt_core_tools(&mut agent);
    let mut metrics = TurnMetrics::default();
    let mut batch = ResponseBatch::default();

    // An unregistered tool fails in the registry rather than running
    // anything, which is all this needs to reach both boundaries.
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
            &completed(CompletedReason::Final),
            &mut batch,
            &mut metrics,
            &cancellation(),
        )
        .await
        .unwrap();

    let blank = agent
        .context
        .histories()
        .iter()
        .filter(|message| matches!(message, Message::Assistant(text) if text.trim().is_empty()))
        .count();

    assert_eq!(blank, 0, "an empty assistant turn must never be recorded");
    assert!(
        agent
            .context
            .histories()
            .iter()
            .any(|message| matches!(message, Message::ToolCall { .. })),
        "the call itself is still recorded"
    );
}

#[test]
fn rebroadcast_replays_prompts_and_responses_in_order() {
    let agent = agent_with_histories(vec![
        Message::System("workspace info".to_owned()),
        Message::User("first question".into()),
        Message::Assistant("first answer".to_owned()),
        Message::User("second question".into()),
        Message::Assistant("second answer".to_owned()),
    ]);
    let mut receiver = agent.subscribe_view();

    agent.rebroadcast_all_view();

    let events = drain(&mut receiver);
    let described = events
        .iter()
        .map(|event| match event {
            AgentViewEvent::Prompt(prompt) => format!("prompt:{prompt}"),
            AgentViewEvent::TextDelta(delta) => format!("text:{delta}"),
            AgentViewEvent::Completed => "completed".to_owned(),
            other => format!("unexpected:{other:?}"),
        })
        .collect::<Vec<_>>();

    assert_eq!(
        described,
        [
            "prompt:first question",
            "text:first answer",
            "completed",
            "prompt:second question",
            "text:second answer",
            "completed",
        ]
    );
}

#[test]
fn rebroadcast_hides_system_messages() {
    let agent = agent_with_histories(vec![
        Message::System("global prompts".to_owned()),
        Message::System("workspace info".to_owned()),
    ]);
    let mut receiver = agent.subscribe_view();

    agent.rebroadcast_all_view();

    assert!(drain(&mut receiver).is_empty());
}

#[test]
fn rebroadcast_pairs_a_tool_call_with_its_result() {
    let mut agent = agent_with_histories(vec![
        Message::ToolCall {
            call_id: "call-1".to_owned(),
            name: "bash".to_owned(),
            arguments: json!({"action": "run_blocking", "command": "cargo test"}).to_string(),
        },
        Message::ToolCallResult {
            call_id: "call-1".to_owned(),
            output: json!({"stdout": "ok", "exit_code": 0}).to_string(),
            summary: None,
            images: Vec::new(),
        },
    ]);
    adopt_core_tools(&mut agent);
    let mut receiver = agent.subscribe_view();

    agent.rebroadcast_all_view();

    let events = drain(&mut receiver);

    assert_eq!(events.len(), 1, "the result folds into the call it answers");
    assert!(
        matches!(
            &events[0],
            AgentViewEvent::Tool(presentation)
                if presentation.name == "Bash"
                    && presentation.target.as_deref() == Some("cargo test")
                    && matches!(presentation.status, ToolCallStatus::Succeeded)
        ),
        "unexpected replay: {:?}",
        events[0]
    );
}

#[test]
fn rebroadcast_reads_a_persisted_error_back_as_a_failure() {
    let mut agent = agent_with_histories(vec![
        Message::ToolCall {
            call_id: "call-1".to_owned(),
            name: "bash".to_owned(),
            arguments: json!({"action": "run_blocking", "command": "cargo test"}).to_string(),
        },
        Message::ToolCallResult {
            call_id: "call-1".to_owned(),
            output: json!({"error": "command not found"}).to_string(),
            summary: None,
            images: Vec::new(),
        },
    ]);
    adopt_core_tools(&mut agent);
    let mut receiver = agent.subscribe_view();

    agent.rebroadcast_all_view();

    let events = drain(&mut receiver);

    assert!(
        matches!(
            &events[0],
            AgentViewEvent::Tool(presentation)
                if matches!(
                    &presentation.status,
                    ToolCallStatus::Failed { message } if message == "command not found"
                )
        ),
        "unexpected replay: {:?}",
        events[0]
    );
}

#[test]
fn rebroadcast_leaves_an_unanswered_tool_call_running() {
    let mut agent = agent_with_histories(vec![Message::ToolCall {
        call_id: "call-1".to_owned(),
        name: "bash".to_owned(),
        arguments: json!({"action": "run_blocking", "command": "cargo test"}).to_string(),
    }]);
    adopt_core_tools(&mut agent);
    let mut receiver = agent.subscribe_view();

    agent.rebroadcast_all_view();

    let events = drain(&mut receiver);

    assert!(
        matches!(
            &events[0],
            AgentViewEvent::Tool(presentation)
                if matches!(presentation.status, ToolCallStatus::Running)
        ),
        "unexpected replay: {:?}",
        events[0]
    );
}

#[test]
fn a_persisted_output_that_is_not_json_replays_as_a_success() {
    let result = replayed_result("call-1", "plain text output");

    assert!(matches!(
        result.outcome(),
        crate::tool::ToolCallOutcome::Success(Value::String(text)) if text == "plain text output"
    ));
}

#[test]
fn internal_bash_tool_uses_bash_presenter() {
    let mut agent = Agent::new(TestProvider);
    adopt_core_tools(&mut agent);
    let call = ToolCall::new(
        "call-1",
        "bash",
        json!({
            "action": "run_blocking",
            "command": "cargo test",
        }),
    );

    let presentation = agent.tool.present_running(&call);

    assert_eq!(presentation.name, "Bash");
    assert_eq!(presentation.label, "built-in");
    assert_eq!(presentation.target.as_deref(), Some("cargo test"));
    assert!(matches!(presentation.status, ToolCallStatus::Running));
}

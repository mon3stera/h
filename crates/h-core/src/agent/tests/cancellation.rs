//! Tests for cancelling an active turn, its stream, and its tool calls.

use super::*;

#[tokio::test]
async fn cancellation_between_events_drops_the_stream_and_keeps_user_prompts() {
    let (polled, dropped) = (Arc::new(Notify::new()), Arc::new(AtomicBool::new(false)));
    let mut agent = Agent::new(PendingStreamProvider {
        polled: polled.clone(),
        dropped: dropped.clone(),
    });
    let mut events = agent.subscribe_view();

    agent.append_prompt("earlier prompt".into());

    let cancellation = cancellation();
    let trigger = cancellation.clone();
    let canceller = tokio::spawn(async move {
        polled.notified().await;
        trigger.cancel();
    });

    agent
        .continue_turn("cancel this prompt", cancellation)
        .await
        .unwrap();
    canceller.await.unwrap();

    assert!(
        dropped.load(Ordering::SeqCst),
        "dropping the provider stream terminates its HTTP/SSE connection"
    );
    assert_eq!(
        agent.prompts(),
        ["earlier prompt", "cancel this prompt"],
        "cancellation must not roll back user input"
    );

    let seen = drain(&mut events);
    assert!(seen.iter().any(
        |event| matches!(event, AgentViewEvent::Err(message) if message == "Interrupted by user")
    ));
    assert!(seen.iter().any(|event| matches!(
        event,
        AgentViewEvent::TurnFinished {
            completed: false,
            ..
        }
    )));
}

#[tokio::test]
async fn cancellation_preserves_text_received_before_the_next_stream_event() {
    let handled = Arc::new(Notify::new());
    let mut agent = Agent::new(PartialProvider {
        handled: handled.clone(),
    });

    let cancellation = cancellation();
    let trigger = cancellation.clone();
    let canceller = tokio::spawn(async move {
        handled.notified().await;
        trigger.cancel();
    });

    agent
        .continue_turn("start answering", cancellation)
        .await
        .unwrap();
    canceller.await.unwrap();

    assert!(agent.context.histories().iter().any(|message| {
        matches!(message, Message::Assistant(text) if text == "partial answer")
    }));
}

#[tokio::test]
async fn cancelling_a_tool_batch_interrupts_the_active_and_queued_calls() {
    let (started, cancelled) = (Arc::new(Notify::new()), Arc::new(AtomicBool::new(false)));
    let calls = vec![
        ToolCall::new("call-1", "blocking", json!({})),
        ToolCall::new("call-2", "missing", json!({})),
    ];
    let mut agent = Agent::new(ToolProvider { calls });

    agent.tool_registry_mut().register(BlockingTool {
        started: started.clone(),
        cancelled: cancelled.clone(),
    });

    let cancellation = cancellation();
    let trigger = cancellation.clone();
    let canceller = tokio::spawn(async move {
        started.notified().await;
        trigger.cancel();
    });

    agent
        .continue_turn("run the blocking tool", cancellation)
        .await
        .unwrap();
    canceller.await.unwrap();

    assert!(
        cancelled.load(Ordering::SeqCst),
        "the registry must delegate cancellation to the active tool"
    );

    let histories = agent.context.histories();
    let call_count = histories
        .iter()
        .filter(|message| matches!(message, Message::ToolCall { .. }))
        .count();
    let results = histories
        .iter()
        .filter_map(|message| match message {
            Message::ToolCallResult {
                call_id, output, ..
            } => Some((call_id, output)),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(call_count, 2);
    assert_eq!(results.len(), 2);
    assert!(
        results
            .iter()
            .zip(["call-1", "call-2"])
            .all(|((call_id, output), expected_id)| {
                *call_id == expected_id
                    && serde_json::from_str::<Value>(output).unwrap()
                        == json!({"error": INTERRUPTED_BY_USER})
            })
    );
    assert!(matches!(
        histories,
        [
            Message::User(_),
            Message::ToolCall { call_id: call_1, .. },
            Message::ToolCall { call_id: call_2, .. },
            Message::ToolCallResult { call_id: result_1, .. },
            Message::ToolCallResult { call_id: result_2, .. },
        ] if call_1 == "call-1"
            && call_2 == "call-2"
            && result_1 == call_1
            && result_2 == call_2
    ));
}

#[tokio::test]
async fn cancellation_before_event_handling_interrupts_buffered_tool_calls() {
    let cancellation = cancellation();
    let mut agent = Agent::new(CancelAfterToolCallProvider {
        cancellation: cancellation.clone(),
    });

    agent
        .continue_turn("run a tool", cancellation)
        .await
        .unwrap();

    assert!(matches!(
        agent.context.histories(),
        [
            Message::User(_),
            Message::ToolCall { call_id: call, .. },
            Message::ToolCallResult {
                call_id: result,
                output,
                ..
            },
        ] if call == "call-1"
            && result == call
            && serde_json::from_str::<Value>(output).unwrap()
                == json!({"error": INTERRUPTED_BY_USER})
    ));
}

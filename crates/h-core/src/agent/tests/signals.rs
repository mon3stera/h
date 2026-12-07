//! Tests for provider signal handling and how a turn reports completion.

use super::*;

#[tokio::test]
async fn reasoning_signals_are_stored_without_view_content() {
    let reasoning =
        br#"{"type":"reasoning","id":"rs-1","summary":[],"encrypted_content":"opaque"}"#.to_vec();
    let mut agent = Agent::new(TestProvider);
    let mut events = agent.subscribe_view();
    let mut metrics = TurnMetrics::new();
    let mut batch = ResponseBatch::default();

    agent
        .handle_signal(
            &ProviderSignal::Reasoning(reasoning.clone()),
            &mut batch,
            &mut metrics,
            &cancellation(),
        )
        .await
        .unwrap();

    assert!(matches!(
        agent.context.histories(),
        [Message::Reasoning(item)] if item == &reasoning
    ));
    let emitted = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        emitted
            .iter()
            .all(|event| matches!(event, AgentViewEvent::TokenUsage { .. }))
    );

    agent.rebroadcast_all_view();
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn search_signals_are_stored_and_sent_to_the_view() {
    let search = Search::new(
        "ws-1",
        SearchStatus::Succeeded,
        Some(SearchAction::Query {
            query: "Rust async runtimes".to_owned(),
            sources: Vec::new(),
        }),
        br#"{"type":"web_search_call","id":"ws-1"}"#.to_vec(),
    );
    let mut agent = Agent::new(TestProvider);
    let mut events = agent.subscribe_view();
    let mut metrics = TurnMetrics::new();
    let mut batch = ResponseBatch::default();

    agent
        .handle_signal(
            &ProviderSignal::Search(search.clone()),
            &mut batch,
            &mut metrics,
            &cancellation(),
        )
        .await
        .unwrap();

    assert!(matches!(
        agent.context.histories(),
        [Message::Search(item)] if item == &search
    ));
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(
        |event| matches!(event, AgentViewEvent::Search(item) if item == SearchView::from(&search))
    ));

    agent.rebroadcast_all_view();
    assert!(matches!(
        events.try_recv(),
        Ok(AgentViewEvent::Search(item)) if item == SearchView::from(&search)
    ));
}

#[tokio::test]
async fn a_turn_that_reaches_a_final_answer_reports_it_completed() {
    let mut agent = Agent::new(ScriptedProvider::new([CompletedReason::Final]));
    let mut events = agent.subscribe_view();

    agent
        .continue_turn("ask something", cancellation())
        .await
        .unwrap();

    assert_eq!(
        turn_finished(&mut events),
        Some(true),
        "the view needs this to decide whether to summarise the wait"
    );
}

#[tokio::test]
async fn a_tool_round_does_not_end_the_turn() {
    let mut agent = Agent::new(ScriptedProvider::new([
        CompletedReason::NeedCall,
        CompletedReason::Final,
    ]));
    let mut events = agent.subscribe_view();

    agent
        .continue_turn("ask something", cancellation())
        .await
        .unwrap();

    assert_eq!(
        turn_finished(&mut events),
        Some(true),
        "the final answer came on the second request, and it still counts"
    );
}

#[tokio::test]
async fn every_call_precedes_every_result_from_the_same_response() {
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let reasoning =
        br#"{"type":"reasoning","content":[{"type":"reasoning_text","text":"inspect"}]}"#.to_vec();
    let provider = SignalProvider::new(
        [
            vec![
                ProviderSignal::Reasoning(reasoning.clone()),
                ProviderSignal::TextDelta("I will inspect the environment.".to_owned()),
                ProviderSignal::ToolCallStarted(ToolCall::new("call-1", "missing", json!({}))),
                ProviderSignal::ToolCallStarted(ToolCall::new("call-2", "missing", json!({}))),
                ProviderSignal::ToolCallStarted(ToolCall::new("call-3", "missing", json!({}))),
                completed(CompletedReason::NeedCall),
            ],
            vec![completed(CompletedReason::Final)],
        ],
        text_bytes,
    )
    .record_inputs(inputs.clone());
    let mut agent = Agent::new(provider);

    agent
        .continue_turn("inspect the environment", cancellation())
        .await
        .unwrap();

    let inputs = inputs.lock().unwrap();
    assert_eq!(inputs.len(), 2);
    assert!(matches!(
        inputs[1].as_slice(),
        [
            Message::User(_),
            Message::Reasoning(stored_reasoning),
            Message::Assistant(text),
            Message::ToolCall { call_id: call_1, .. },
            Message::ToolCall { call_id: call_2, .. },
            Message::ToolCall { call_id: call_3, .. },
            Message::ToolCallResult { call_id: result_1, .. },
            Message::ToolCallResult { call_id: result_2, .. },
            Message::ToolCallResult { call_id: result_3, .. },
        ] if stored_reasoning == &reasoning
            && text == "I will inspect the environment."
            && call_1 == "call-1"
            && call_2 == "call-2"
            && call_3 == "call-3"
            && result_1 == call_1
            && result_2 == call_2
            && result_3 == call_3
    ));
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_never_reached_a_final_answer_reports_that() {
    let mut agent = Agent::new(ScriptedProvider::new([CompletedReason::NeedCall]));
    let mut events = agent.subscribe_view();

    let error = agent
        .continue_turn("ask something", cancellation())
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("provider stream ended before response.completed")
    );
    assert_eq!(turn_finished(&mut events), Some(false));
}

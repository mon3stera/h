//! Tests for context and turn token accounting and session usage.

use super::*;

#[tokio::test]
async fn local_estimates_accumulate_across_every_request_in_a_turn() {
    let mut agent = Agent::new(EstimatingProvider::new([
        CompletedReason::NeedCall,
        CompletedReason::Final,
    ]));
    let mut events = agent.subscribe_view();

    agent
        .continue_turn("ask something", cancellation())
        .await
        .unwrap();

    let seen = drain(&mut events);
    let last_usage = seen.iter().rev().find_map(|event| match event {
        AgentViewEvent::TokenUsage { context, turn } => Some((*context, *turn)),
        _ => None,
    });

    assert_eq!(last_usage, Some((Some(1), Some(2))));
    assert_eq!(agent.context.token_count(), Some(1));
}

#[tokio::test]
async fn request_input_is_counted_before_the_first_stream_event() {
    let (polled, dropped) = (Arc::new(Notify::new()), Arc::new(AtomicBool::new(false)));
    let mut agent = Agent::new(PendingStreamProvider {
        polled: polled.clone(),
        dropped: dropped.clone(),
    });
    let mut events = agent.subscribe_view();
    let cancellation = cancellation();
    let trigger = cancellation.clone();

    let run = tokio::spawn(async move {
        let result = agent.continue_turn("wait for output", cancellation).await;

        (agent, result)
    });

    polled.notified().await;
    let seen = drain(&mut events);

    assert!(seen.iter().any(|event| matches!(
        event,
        AgentViewEvent::TokenUsage {
            context: Some(10),
            turn: Some(10),
        }
    )));

    trigger.cancel();
    let (_, result) = run.await.unwrap();

    result.unwrap();
    assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn text_deltas_update_turn_and_context_estimates_before_completion() {
    let handled = Arc::new(Notify::new());
    let mut agent = Agent::new(PartialProvider { handled });
    let mut events = agent.subscribe_view();
    let cancellation = cancellation();
    let trigger = cancellation.clone();

    let run = tokio::spawn(async move {
        let result = agent.continue_turn("start answering", cancellation).await;

        (agent, result)
    });

    let completed = tokio::time::timeout(Duration::from_secs(1), async {
        let mut completed = false;

        loop {
            match events.recv().await.unwrap() {
                AgentViewEvent::Completed => completed = true,
                AgentViewEvent::TokenUsage {
                    context: Some(20),
                    turn: Some(24),
                } => break completed,
                _ => {}
            }
        }
    })
    .await
    .unwrap();

    assert!(
        !completed,
        "the stream is still waiting for its completion event"
    );

    trigger.cancel();
    let (_, result) = run.await.unwrap();

    result.unwrap();
}

#[tokio::test]
async fn request_and_output_estimates_accumulate_across_small_rounds() {
    let mut agent = Agent::new(SignalProvider::new(
        [
            vec![
                ModelSignal::TextDelta("one".to_owned()),
                completed(CompletedReason::NeedCall),
            ],
            vec![
                ModelSignal::TextDelta("two".to_owned()),
                completed(CompletedReason::Final),
            ],
        ],
        text_bytes,
    ));
    let mut events = agent.subscribe_view();

    agent
        .continue_turn("ask something", cancellation())
        .await
        .unwrap();

    let last_usage = drain(&mut events)
        .into_iter()
        .rev()
        .find_map(|event| match event {
            AgentViewEvent::TokenUsage { context, turn } => Some((context, turn)),
            _ => None,
        });

    assert_eq!(last_usage, Some((Some(30), Some(36))));
}

#[tokio::test]
async fn provider_reported_usage_anchors_context_and_turn_totals() {
    let mut agent = Agent::new(SignalProvider::new(
        [
            vec![
                ModelSignal::TextDelta("one".to_owned()),
                completed_with_usage(50, 4),
            ],
            vec![
                ModelSignal::TextDelta("two".to_owned()),
                completed_with_usage(60, 5),
            ],
        ],
        text_bytes,
    ));
    let mut events = agent.subscribe_view();

    agent
        .continue_turn("first ask", cancellation())
        .await
        .unwrap();
    agent
        .continue_turn("second ask", cancellation())
        .await
        .unwrap();

    let usages = drain(&mut events)
        .into_iter()
        .filter_map(|event| match event {
            AgentViewEvent::TokenUsage { context, turn } => Some((context, turn)),
            _ => None,
        })
        .collect::<Vec<_>>();

    // The first settle replaces the local estimates with the provider's
    // exact count (input 50 + output 4 = context 54, turn total 54).
    assert!(
        usages.contains(&(Some(54), Some(54))),
        "the first settle uses the reported usage: {usages:?}"
    );
    // While the second request streams, the display rides on the measured
    // base (54) plus the locally estimated tail ("two" = 3 bytes), while
    // the turn total stays a local estimate until the report arrives.
    assert!(
        usages.contains(&(Some(57), Some(33))),
        "the streaming tail is estimated on top of the measured base: {usages:?}"
    );
    // The second settle re-anchors: context 60 + 5; its turn total is
    // that request's authoritative total (each continue_turn has its own
    // metrics, so totals do not accumulate across calls).
    assert!(
        usages.contains(&(Some(65), Some(65))),
        "the second settle replaces the local tail with the new report: {usages:?}"
    );
    assert_eq!(
        agent.context.token_count(),
        Some(65),
        "the archived count keeps the last authoritative size"
    );
}

#[tokio::test]
async fn session_usage_aggregates_cache_reads_and_writes() {
    let mut agent = Agent::new(SignalProvider::new(
        [
            vec![completed_with_full_usage(50, 4, Some(40), Some(30))],
            vec![completed_with_full_usage(60, 5, Some(50), Some(10))],
        ],
        text_bytes,
    ));
    let mut events = agent.subscribe_view();

    agent
        .continue_turn("first ask", cancellation())
        .await
        .unwrap();
    agent
        .continue_turn("second ask", cancellation())
        .await
        .unwrap();

    let totals = drain(&mut events)
        .into_iter()
        .filter_map(|event| match event {
            AgentViewEvent::SessionUsage {
                input_tokens,
                output_tokens,
                cached_tokens,
                cache_write_tokens,
            } => Some((
                input_tokens,
                output_tokens,
                cached_tokens,
                cache_write_tokens,
            )),
            _ => None,
        })
        .collect::<Vec<_>>();

    // After the first request the totals equal that request; the second
    // request accumulates on top: input 50+60, output 4+5, reads 40+50,
    // writes 30+10.
    assert_eq!(totals.first(), Some(&(50, 4, 40, 30)));
    assert_eq!(totals.last(), Some(&(110, 9, 90, 40)));
}

#[tokio::test]
async fn chunked_text_is_retokenized_as_one_response() {
    let mut agent = Agent::new(SignalProvider::new(
        [vec![
            ModelSignal::TextDelta("hel".to_owned()),
            ModelSignal::TextDelta("lo".to_owned()),
            completed(CompletedReason::Final),
        ]],
        boundary_tokens,
    ));
    let mut events = agent.subscribe_view();

    agent
        .continue_turn("say hello", cancellation())
        .await
        .unwrap();

    let turns = drain(&mut events)
        .into_iter()
        .filter_map(|event| match event {
            AgentViewEvent::TokenUsage {
                turn: Some(turn), ..
            } => Some(turn),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert!(
        turns.contains(&12),
        "the first chunk is estimated while streaming"
    );
    assert_eq!(turns.last(), Some(&11));
    assert!(
        !turns.contains(&14),
        "chunks are not estimated independently and summed"
    );
}

#[tokio::test]
async fn context_breakdown_updates_at_request_boundaries_and_after_clear() {
    let mut agent = Agent::new(SignalProvider::new(
        [vec![
            ModelSignal::TextDelta("answer".to_owned()),
            completed(CompletedReason::Final),
        ]],
        |messages| 10 + messages.len(),
    ));
    agent
        .with_context_breakdown(true)
        .with_system_prompt("system");
    let archive = TempArchive::new();
    agent.with_archive_dir(&archive.path);
    let mut events = agent.subscribe_view();
    agent.initialize().unwrap();

    let breakdowns = |events: &mut UnboundedReceiver<AgentViewEvent>| {
        drain(events)
            .into_iter()
            .filter_map(|event| match event {
                AgentViewEvent::ContextBreakdown(Some(data)) => Some(data),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let initial = breakdowns(&mut events);
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].system_prompt, 1, "do not count framing twice");
    assert_eq!(initial[0].conversation, 0);

    agent
        .continue_turn("question", cancellation())
        .await
        .unwrap();
    let turn = breakdowns(&mut events);
    assert_eq!(
        turn.iter()
            .map(|data| data.conversation)
            .collect::<Vec<_>>(),
        [1, 2]
    );

    agent.run_command(Command::Clear).await.unwrap();
    assert_eq!(breakdowns(&mut events), initial);
}

#[test]
fn context_breakdown_keeps_injected_blocks_separate_from_native_message_types() {
    use crate::event::ContextBreakdown;

    let agent = Agent::new(EstimatingProvider::new([]));
    let mut events = agent.subscribe_view();
    let mut agent = agent;
    agent.with_context_breakdown(true);
    agent.broadcast_projected_breakdown(&ContextProjection {
        messages: vec![
            Message::System("system".to_owned()),
            Message::System("injected memory".to_owned()),
            Message::User("injected checkpoint".into()),
            Message::User("ordinary user turn".into()),
            Message::Assistant("answer".to_owned()),
            Message::ToolCall {
                call_id: "call".to_owned(),
                name: "tool".to_owned(),
                arguments: "{}".to_owned(),
            },
            Message::ToolCallResult {
                call_id: "call".to_owned(),
                output: "result".to_owned(),
                summary: None,
                images: Vec::new(),
            },
        ],
        memory: 1..2,
        compartments: 2..3,
    });
    assert!(matches!(
        events.try_recv().unwrap(),
        AgentViewEvent::ContextBreakdown(Some(ContextBreakdown {
            system_prompt: 1,
            memory: 1,
            compartments: 1,
            provider_compaction: 0,
            conversation: 2,
            tool_history: 2,
            tools_and_framing: 0,
        }))
    ));
}

//! Tests for provider request retries and their backoff.

use super::*;

struct PartialRetryProvider {
    point: FailurePoint,
    attempts: AtomicUsize,
    inputs: Arc<Mutex<Vec<Vec<Message>>>>,
}

#[async_trait::async_trait]
impl Provider for PartialRetryProvider {
    fn model(&self) -> &str {
        "partial-retry-model"
    }

    fn thinking_effort(&self) -> Option<&str> {
        None
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    async fn stream(&self, input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        self.inputs.lock().unwrap().push(input.to_vec());
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
        let events = if attempt == 0 {
            let mut events = vec![
                Ok(ProviderSignal::TextDelta("partial answer".to_owned())),
                Ok(ProviderSignal::ToolCallStarted(ToolCall::new(
                    "call-1",
                    "missing",
                    json!({}),
                ))),
                Ok(ProviderSignal::ToolCallStarted(ToolCall::new(
                    "call-2",
                    "missing",
                    json!({}),
                ))),
            ];

            if matches!(self.point, FailurePoint::Stream) {
                events.push(Err(anyhow::anyhow!("stream reset by peer")));
            }

            events
        } else {
            vec![Ok(completed(CompletedReason::Final))]
        };

        Ok(Box::pin(stream::iter(events)))
    }
}

#[test]
fn the_backoff_doubles_from_150ms() {
    assert_eq!(stream_retry_delay(1), Duration::from_millis(150));
    assert_eq!(stream_retry_delay(2), Duration::from_millis(300));
    assert_eq!(stream_retry_delay(3), Duration::from_millis(600));
}

#[tokio::test(start_paused = true)]
async fn a_transient_failure_is_retried_until_the_stream_opens() {
    let mut agent = Agent::new(FlakyProvider::new(FailurePoint::Open, 2));
    let mut events = agent.subscribe_view();
    let started = tokio::time::Instant::now();

    agent
        .continue_turn("retry opening", cancellation())
        .await
        .unwrap();
    assert_eq!(agent.provider.attempts(), 3, "two failures, then a success");
    assert_eq!(
        started.elapsed(),
        Duration::from_millis(450),
        "waited 150ms then 300ms"
    );
    assert_eq!(
        error_messages(&mut events),
        vec!["connection reset by peer", "connection reset by peer"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_stream_that_never_opens_gives_up_after_the_last_attempt() {
    let mut agent = Agent::new(FlakyProvider::new(FailurePoint::Open, usize::MAX));
    let mut events = agent.subscribe_view();
    let started = tokio::time::Instant::now();

    assert!(
        agent
            .continue_turn("keep retrying", cancellation())
            .await
            .is_err()
    );
    assert_eq!(agent.provider.attempts(), STREAM_MAX_ATTEMPTS as usize);
    assert_eq!(
        started.elapsed(),
        Duration::from_millis(1050),
        "waited 150ms, 300ms, 600ms, then stopped"
    );
    assert_eq!(
        error_messages(&mut events),
        vec!["connection reset by peer"; STREAM_MAX_ATTEMPTS as usize]
    );
}

#[tokio::test(start_paused = true)]
async fn a_stream_that_opens_first_try_does_not_wait() {
    let mut agent = Agent::new(FlakyProvider::new(FailurePoint::Open, 0));
    let started = tokio::time::Instant::now();

    agent
        .continue_turn("open once", cancellation())
        .await
        .unwrap();
    assert_eq!(agent.provider.attempts(), 1);
    assert_eq!(started.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_stream_error_is_retried() {
    let mut agent = Agent::new(FlakyProvider::new(FailurePoint::Stream, 1));
    let mut events = agent.subscribe_view();
    let started = tokio::time::Instant::now();

    agent
        .continue_turn("retry an event error", cancellation())
        .await
        .unwrap();

    assert_eq!(agent.provider.attempts(), 2);
    assert_eq!(started.elapsed(), Duration::from_millis(150));
    assert_eq!(error_messages(&mut events), vec!["stream reset by peer"]);
}

#[tokio::test(start_paused = true)]
async fn a_premature_eof_is_retried() {
    let mut agent = Agent::new(FlakyProvider::new(FailurePoint::Eof, 1));
    let mut events = agent.subscribe_view();
    let started = tokio::time::Instant::now();

    agent
        .continue_turn("retry an eof", cancellation())
        .await
        .unwrap();

    assert_eq!(agent.provider.attempts(), 2);
    assert_eq!(started.elapsed(), Duration::from_millis(150));
    assert_eq!(
        error_messages(&mut events),
        vec!["provider stream ended before response.completed"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_provider_decode_error_is_broadcast_and_retried() {
    let mut agent = Agent::new(FlakyProvider::new(FailurePoint::Decode, 1));
    let mut events = agent.subscribe_view();
    let started = tokio::time::Instant::now();

    agent
        .continue_turn("retry a provider event error", cancellation())
        .await
        .unwrap();

    assert_eq!(agent.provider.attempts(), 2);
    assert_eq!(started.elapsed(), Duration::from_millis(150));
    assert_eq!(error_messages(&mut events), vec!["provider response error"]);
}

#[tokio::test(start_paused = true)]
async fn retries_continue_from_ordered_partial_output() {
    for point in [FailurePoint::Stream, FailurePoint::Eof] {
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let mut agent = Agent::new(PartialRetryProvider {
            point,
            attempts: AtomicUsize::new(0),
            inputs: inputs.clone(),
        });

        agent
            .continue_turn("start answering", cancellation())
            .await
            .unwrap();

        let inputs = inputs.lock().unwrap();
        assert_eq!(inputs.len(), 2);
        assert!(matches!(
            inputs[1].as_slice(),
            [
                Message::User(_),
                Message::Assistant(text),
                Message::ToolCall { call_id: call_1, .. },
                Message::ToolCall { call_id: call_2, .. },
                Message::ToolCallResult { call_id: result_1, .. },
                Message::ToolCallResult { call_id: result_2, .. },
            ] if text == "partial answer"
                && call_1 == "call-1"
                && call_2 == "call-2"
                && result_1 == call_1
                && result_2 == call_2
        ));
    }
}

#[tokio::test]
async fn a_cancelled_stream_open_never_contacts_the_provider() {
    let agent = Agent::new(FlakyProvider::new(FailurePoint::Open, 0));
    let cancellation = cancellation();

    cancellation.cancel();
    let messages = agent.context.provider_messages();
    let stream = agent.open_stream(messages, &cancellation).await.unwrap();

    assert!(stream.is_none());
    assert_eq!(agent.provider.attempts(), 0);
}

//! Tests for the agent loop, with the fake providers, tools, and helpers
//! the topic modules share.

use std::{
    fs as std_fs,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use futures::{Stream, StreamExt, stream};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use super::*;
use super::{
    metrics::{ResponseBatch, TurnMetrics},
    session::replayed_result,
    stream::{RequestAttempt, STREAM_MAX_ATTEMPTS, stream_retry_delay},
    turn::INTERRUPTED_BY_USER,
};
use crate::{
    command::Command,
    context::{Message, Search, SearchAction, SearchStatus, SearchView, SessionTotals},
    event::{CompletedReason, ProviderSignal, Usage},
    pipeline::StepReport,
    provider::{Compaction, Identity, Protocol, ProviderEventStream},
    tool::{
        FileBufferStore, ReadFileTool, Summary, ToolCall, ToolCallResult, ToolCallStatus,
        ToolDefinition, ToolOutput, TypedTool,
    },
};

fn cancellation() -> CancellationToken {
    CancellationToken::new()
}

struct TempArchive {
    path: PathBuf,
}

impl TempArchive {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("h-agent-archive-{}", Uuid::new_v4()));
        std_fs::create_dir_all(&path).unwrap();

        Self { path }
    }
}

impl Drop for TempArchive {
    fn drop(&mut self) {
        let _ = std_fs::remove_dir_all(&self.path);
    }
}

fn completed(reason: CompletedReason) -> ProviderSignal {
    ProviderSignal::Completed {
        reason,
        usage: None,
    }
}

fn completed_with_usage(input_tokens: usize, output_tokens: usize) -> ProviderSignal {
    completed_with_full_usage(input_tokens, output_tokens, None, None)
}

fn completed_with_full_usage(
    input_tokens: usize,
    output_tokens: usize,
    cached_tokens: Option<usize>,
    cache_write_tokens: Option<usize>,
) -> ProviderSignal {
    ProviderSignal::Completed {
        reason: CompletedReason::Final,
        usage: Some(Usage {
            input_tokens,
            output_tokens,
            cached_tokens,
            cache_write_tokens,
        }),
    }
}

/// A provider that can say which upstream it addresses, for resume
/// constraint tests. Its stream is empty because those tests never run a
/// turn.
struct IdentifiedProvider {
    identity: Identity,
}

#[async_trait::async_trait]
impl Provider for IdentifiedProvider {
    fn model(&self) -> &str {
        "identified-model"
    }

    fn thinking_effort(&self) -> Option<&str> {
        None
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    fn identity(&self) -> Option<Identity> {
        Some(self.identity.clone())
    }

    async fn stream(&self, _input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        Ok(Box::pin(stream::empty()))
    }
}

struct TestProvider;

#[async_trait::async_trait]
impl Provider for TestProvider {
    fn model(&self) -> &str {
        "test-model"
    }

    fn thinking_effort(&self) -> Option<&str> {
        Some("high")
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    fn estimate_request_tokens(&self, input: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(Some(input.len()))
    }

    fn estimate_output_tokens(&self, output: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(Some(output.len()))
    }

    async fn stream(&self, _input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        Ok(Box::pin(stream::empty()))
    }
}

struct CompactingProvider {
    input: Arc<Mutex<Vec<Message>>>,
    stream_saw_compaction: Option<Arc<AtomicBool>>,
}

#[async_trait::async_trait]
impl Provider for CompactingProvider {
    fn model(&self) -> &str {
        "compacting-model"
    }

    fn thinking_effort(&self) -> Option<&str> {
        None
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    fn estimate_request_tokens(&self, input: &[Message]) -> anyhow::Result<Option<usize>> {
        let count = if input
            .iter()
            .any(|message| matches!(message, Message::Compaction(_)))
        {
            50
        } else {
            input.len().saturating_mul(100)
        };

        Ok(Some(count))
    }

    fn estimate_output_tokens(&self, output: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(Some(output.len().saturating_mul(20)))
    }

    async fn compact(&self, input: &[Message]) -> anyhow::Result<Option<Compaction>> {
        *self.input.lock().unwrap() = input.to_vec();

        let state = serde_json::to_vec(&json!([{
            "type": "compaction",
            "id": "cmp-1",
            "encrypted_content": "opaque",
        }]))?;

        Ok(Some(Compaction::new(state, Some(30))))
    }

    async fn stream(&self, input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        if let Some(stream_saw_compaction) = &self.stream_saw_compaction {
            let compacted = !self.input.lock().unwrap().is_empty()
                && input
                    .iter()
                    .any(|message| matches!(message, Message::Compaction(_)));

            stream_saw_compaction.store(compacted, Ordering::SeqCst);
        }

        Ok(Box::pin(stream::once(async {
            Ok(completed(CompletedReason::Final))
        })))
    }
}

struct CapturingProvider {
    input: Arc<Mutex<Vec<Message>>>,
}

#[async_trait::async_trait]
impl Provider for CapturingProvider {
    fn model(&self) -> &str {
        "capturing-model"
    }

    fn thinking_effort(&self) -> Option<&str> {
        None
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    async fn stream(&self, input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        *self.input.lock().unwrap() = input.to_vec();
        Ok(Box::pin(stream::empty()))
    }
}

struct PendingStream {
    polled: Arc<Notify>,
    dropped: Arc<AtomicBool>,
}

impl Stream for PendingStream {
    type Item = anyhow::Result<ProviderSignal>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        self.polled.notify_one();
        Poll::Pending
    }
}

impl Drop for PendingStream {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

struct PendingStreamProvider {
    polled: Arc<Notify>,
    dropped: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl Provider for PendingStreamProvider {
    fn model(&self) -> &str {
        "pending-model"
    }

    fn thinking_effort(&self) -> Option<&str> {
        None
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    fn estimate_request_tokens(&self, input: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(Some(input.len().saturating_mul(10)))
    }

    fn estimate_output_tokens(&self, output: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(Some(text_bytes(output)))
    }

    async fn stream(&self, _input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        Ok(Box::pin(PendingStream {
            polled: self.polled.clone(),
            dropped: self.dropped.clone(),
        }))
    }
}

struct PartialProvider {
    handled: Arc<Notify>,
}

#[async_trait::async_trait]
impl Provider for PartialProvider {
    fn model(&self) -> &str {
        "partial-model"
    }

    fn thinking_effort(&self) -> Option<&str> {
        None
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    fn estimate_request_tokens(&self, input: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(Some(input.len().saturating_mul(10)))
    }

    fn estimate_output_tokens(&self, output: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(Some(text_bytes(output)))
    }

    async fn stream(&self, _input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        self.handled.notify_one();
        let events =
            stream::once(async { Ok(ProviderSignal::TextDelta("partial answer".to_owned())) })
                .chain(stream::pending());

        Ok(Box::pin(events))
    }
}

struct ToolProvider {
    calls: Vec<ToolCall>,
}

#[async_trait::async_trait]
impl Provider for ToolProvider {
    fn model(&self) -> &str {
        "tool-model"
    }

    fn thinking_effort(&self) -> Option<&str> {
        None
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    async fn stream(&self, _input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        let mut events = self
            .calls
            .iter()
            .cloned()
            .map(ProviderSignal::ToolCallStarted)
            .collect::<Vec<_>>();
        events.push(completed(CompletedReason::NeedCall));

        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

struct CancelAfterToolCallStream {
    cancellation: CancellationToken,
    state: u8,
}

impl Stream for CancelAfterToolCallStream {
    type Item = anyhow::Result<ProviderSignal>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        let event = match self.state {
            0 => ProviderSignal::ToolCallStarted(ToolCall::new("call-1", "missing", json!({}))),
            1 => {
                self.cancellation.cancel();
                ProviderSignal::Unsupported
            }
            _ => return Poll::Pending,
        };
        self.state += 1;

        Poll::Ready(Some(Ok(event)))
    }
}

struct CancelAfterToolCallProvider {
    cancellation: CancellationToken,
}

#[async_trait::async_trait]
impl Provider for CancelAfterToolCallProvider {
    fn model(&self) -> &str {
        "cancel-after-tool-call-model"
    }

    fn thinking_effort(&self) -> Option<&str> {
        None
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    async fn stream(&self, _input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        Ok(Box::pin(CancelAfterToolCallStream {
            cancellation: self.cancellation.clone(),
            state: 0,
        }))
    }
}

#[derive(Clone, Deserialize, JsonSchema)]
struct BlockingArgs {}

#[derive(Serialize)]
struct BlockingOutput {}

struct BlockingTool {
    started: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl TypedTool for BlockingTool {
    type Arguments = BlockingArgs;
    type Output = BlockingOutput;

    fn name(&self) -> &'static str {
        "blocking"
    }

    fn description(&self) -> &'static str {
        "wait forever for cancellation tests"
    }

    async fn call(&self, _arguments: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        self.started.notify_one();
        std::future::pending().await
    }

    async fn cancel(&self, _arguments: Self::Arguments) -> anyhow::Result<()> {
        self.cancelled.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// Reports a scripted completion reason per provider request, so a turn that
/// spans several rounds can be driven without a provider.
///
/// Once the script runs out it reports nothing, which exercises the
/// premature-EOF path. A provider that answered `NeedCall` forever would
/// keep [`Agent::run_turn`] opening fresh requests and never return.
struct ScriptedProvider {
    reasons: Mutex<std::collections::VecDeque<CompletedReason>>,
}

impl ScriptedProvider {
    fn new(reasons: impl IntoIterator<Item = CompletedReason>) -> Self {
        Self {
            reasons: Mutex::new(reasons.into_iter().collect()),
        }
    }
}

#[async_trait::async_trait]
impl Provider for ScriptedProvider {
    fn model(&self) -> &str {
        "scripted-model"
    }

    fn thinking_effort(&self) -> Option<&str> {
        None
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    async fn stream(&self, _input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        let signal = self
            .reasons
            .lock()
            .unwrap()
            .pop_front()
            .map_or(ProviderSignal::Unsupported, completed);

        Ok(Box::pin(stream::once(async move { Ok(signal) })))
    }
}

struct EstimatingProvider {
    completions: Mutex<std::collections::VecDeque<CompletedReason>>,
}

impl EstimatingProvider {
    fn new(completions: impl IntoIterator<Item = CompletedReason>) -> Self {
        Self {
            completions: Mutex::new(completions.into_iter().collect()),
        }
    }
}

#[async_trait::async_trait]
impl Provider for EstimatingProvider {
    fn model(&self) -> &str {
        "estimating-model"
    }

    fn thinking_effort(&self) -> Option<&str> {
        None
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    fn estimate_request_tokens(&self, input: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(Some(input.len()))
    }

    fn estimate_output_tokens(&self, output: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(Some(output.len()))
    }

    async fn stream(&self, _input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        let signal = self
            .completions
            .lock()
            .unwrap()
            .pop_front()
            .map_or(ProviderSignal::Unsupported, completed);

        Ok(Box::pin(stream::once(async move { Ok(signal) })))
    }
}

struct SignalProvider {
    streams: Mutex<std::collections::VecDeque<Vec<ProviderSignal>>>,
    estimate_output: fn(&[Message]) -> usize,
    inputs: Option<Arc<Mutex<Vec<Vec<Message>>>>>,
}

impl SignalProvider {
    fn new(
        streams: impl IntoIterator<Item = Vec<ProviderSignal>>,
        estimate_output: fn(&[Message]) -> usize,
    ) -> Self {
        Self {
            streams: Mutex::new(streams.into_iter().collect()),
            estimate_output,
            inputs: None,
        }
    }

    fn record_inputs(mut self, inputs: Arc<Mutex<Vec<Vec<Message>>>>) -> Self {
        self.inputs = Some(inputs);
        self
    }
}

#[async_trait::async_trait]
impl Provider for SignalProvider {
    fn model(&self) -> &str {
        "signal-model"
    }

    fn thinking_effort(&self) -> Option<&str> {
        None
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    fn estimate_request_tokens(&self, input: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(Some(input.len().saturating_mul(10)))
    }

    fn estimate_output_tokens(&self, output: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(Some((self.estimate_output)(output)))
    }

    async fn stream(&self, input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        if let Some(inputs) = &self.inputs {
            inputs.lock().unwrap().push(input.to_vec());
        }

        let events = self.streams.lock().unwrap().pop_front().unwrap_or_default();

        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

fn text_bytes(output: &[Message]) -> usize {
    output
        .iter()
        .filter_map(|message| match message {
            Message::Assistant(text) => Some(text.len()),
            _ => None,
        })
        .sum()
}

fn boundary_tokens(output: &[Message]) -> usize {
    let text = output
        .iter()
        .filter_map(|message| match message {
            Message::Assistant(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();

    match text.as_str() {
        "" => 0,
        "hel" | "lo" => 2,
        "hello" => 1,
        _ => text.len(),
    }
}

fn turn_finished(events: &mut UnboundedReceiver<AgentViewEvent>) -> Option<bool> {
    std::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
        AgentViewEvent::TurnFinished { completed, .. } => Some(completed),
        _ => None,
    })
}

fn error_messages(events: &mut UnboundedReceiver<AgentViewEvent>) -> Vec<String> {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AgentViewEvent::Err(message) => Some(message),
            _ => None,
        })
        .collect()
}

async fn receive_turn_finished(events: &mut UnboundedReceiver<AgentViewEvent>) -> bool {
    loop {
        match events.recv().await {
            Some(AgentViewEvent::TurnFinished { completed, .. }) => return completed,
            Some(_) => {}
            None => panic!("the view event stream closed before the turn finished"),
        }
    }
}

#[derive(Clone, Copy)]
enum FailurePoint {
    Open,
    Stream,
    Eof,
    Decode,
}

/// Fails a provider request at one point a set number of times before
/// completing, counting every attempt so the backoff can be asserted on.
struct FlakyProvider {
    point: FailurePoint,
    failures_left: AtomicUsize,
    attempts: AtomicUsize,
}

impl FlakyProvider {
    fn new(point: FailurePoint, failures: usize) -> Self {
        Self {
            point,
            failures_left: AtomicUsize::new(failures),
            attempts: AtomicUsize::new(0),
        }
    }

    fn attempts(&self) -> usize {
        self.attempts.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl Provider for FlakyProvider {
    fn model(&self) -> &str {
        "flaky-model"
    }

    fn thinking_effort(&self) -> Option<&str> {
        None
    }

    fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        Ok(())
    }

    async fn stream(&self, _input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        self.attempts.fetch_add(1, Ordering::SeqCst);

        let should_fail = self
            .failures_left
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok();

        if should_fail {
            return match self.point {
                FailurePoint::Open => anyhow::bail!("connection reset by peer"),
                FailurePoint::Stream => Ok(Box::pin(stream::once(async {
                    Err(anyhow::anyhow!("stream reset by peer"))
                }))),
                FailurePoint::Eof => Ok(Box::pin(stream::empty())),
                FailurePoint::Decode => Ok(Box::pin(stream::once(async {
                    Err(anyhow::anyhow!("provider response error"))
                }))),
            };
        }

        Ok(Box::pin(stream::once(async {
            Ok(completed(CompletedReason::Final))
        })))
    }
}

fn drain(receiver: &mut UnboundedReceiver<AgentViewEvent>) -> Vec<AgentViewEvent> {
    let mut events = Vec::new();

    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }

    events
}

mod cancellation;
mod command_loop;
mod compaction;
mod pipelines;
mod rebroadcast;
mod resume;
mod signals;
mod stream_retry;
mod token_accounting;

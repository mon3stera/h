//! The turn loop: provider requests and their retries, provider signal
//! handling, and tool-call execution through the tool-gate waterfall.

use std::{sync::Arc, time::Instant};

use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use uuid::Uuid;

use super::{
    Agent, AgentToolGate, NextTurn,
    metrics::{ResponseBatch, TurnMetrics},
    stream::{RequestAttempt, STREAM_MAX_ATTEMPTS, stream_retry_delay},
};
use crate::{
    context::{Message, SearchStatus},
    event::{AgentViewEvent, CompletedReason, ModelSignal},
    input::UserInput,
    model::Model,
    pipeline::{
        AgentTurnFinished, AgentTurnStarted, StepReport, TurnFinishedEvent, TurnLifecycleEvent,
    },
    tool::{ToolCall, ToolCallResult, ToolProgressReporter},
};

pub(super) const INTERRUPTED_BY_USER: &str = "interrupted by user";

impl<P> Agent<P>
where
    P: Model,
{
    pub(super) fn append_prompt(&mut self, prompt: UserInput) {
        self.context.histories_mut().push(Message::User(prompt));
    }

    fn merge_text_delta(&mut self) {
        self.context.finalize_buf(Message::Assistant);
        self.context.prepare_buf();
    }

    /// Executes a tool call through the [`AgentToolGate`] waterfall: the
    /// built-in behavior dispatches into the registry; middlewares may deny
    /// the call or rewrite its arguments before that happens.
    pub(super) async fn handle_tool_call(&self, call: &ToolCall) -> ToolCallResult {
        let tool = Arc::clone(&self.tool);
        let view_bus = self.view_bus.clone();

        let execute = move |call: ToolCall| {
            let tool = Arc::clone(&tool);
            let view_bus = view_bus.clone();

            async move {
                let progress_tool = Arc::clone(&tool);
                let progress_call = call.clone();
                let progress = ToolProgressReporter::new(move |update| {
                    view_bus.broadcast(AgentViewEvent::Tool(
                        progress_tool.present_progress(&progress_call, &update),
                    ));
                });

                tool.call_with_progress(&call, progress).await
            }
        };

        match &self.ctx {
            Some(ctx) => {
                ctx.waterfall::<AgentToolGate, _, _>(call.clone(), execute)
                    .await
            }
            None => execute(call.clone()).await,
        }
    }

    fn record_tool_result(&mut self, call: &ToolCall, result: ToolCallResult) {
        let output = result.clone().into_provider_output();

        self.context.histories_mut().push(Message::ToolCallResult {
            call_id: call.id().as_str().to_owned(),
            output,
            summary: result.summary().cloned(),
            images: result.images().to_vec(),
        });

        self.view_bus.broadcast(AgentViewEvent::Tool(
            self.tool.present_completed(call, &result),
        ));
    }

    fn interrupt_tool_calls(&mut self, calls: impl IntoIterator<Item = ToolCall>) {
        for call in calls {
            let result = ToolCallResult::failure(call.id().clone(), INTERRUPTED_BY_USER);
            self.record_tool_result(&call, result);
        }
    }

    pub(super) async fn execute_response_batch(
        &mut self,
        batch: &mut ResponseBatch,
        metrics: &mut TurnMetrics,
        cancellation: &CancellationToken,
    ) -> bool {
        let calls = batch.take();
        if calls.is_empty() {
            return true;
        }

        // Provider output must remain contiguous. Finalize any trailing text
        // before local function outputs are appended to the context.
        self.merge_text_delta();

        let mut calls = calls.into_iter();
        while let Some(call) = calls.next() {
            if cancellation.is_cancelled() {
                self.interrupt_tool_calls(std::iter::once(call).chain(calls));
                return false;
            }

            // Keep the call future in its own scope so cancellation drops it
            // before the explicit tool hook runs. This releases any locks or
            // request handles the hook may need to terminate work.
            let result = {
                let call = self.handle_tool_call(&call);
                tokio::pin!(call);

                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => None,
                    result = &mut call => Some(result),
                }
            };
            let result = match result {
                Some(result) => result,
                None => {
                    if let Err(error) = self.tool.cancel(&call).await {
                        tracing::warn!(
                            event = "tool.cancel.failed",
                            tool_name = call.name(),
                            error_class = "tool_cancel_error",
                            error = error.to_string(),
                        );
                    }

                    ToolCallResult::failure(call.id().clone(), INTERRUPTED_BY_USER)
                }
            };
            let interrupted = cancellation.is_cancelled();

            self.record_tool_result(&call, result);

            if interrupted {
                self.interrupt_tool_calls(calls);
                return false;
            }
        }

        self.prepare_provider_context(metrics, cancellation).await
    }

    pub(super) async fn handle_signal(
        &mut self,
        signal: &ModelSignal,
        batch: &mut ResponseBatch,
        metrics: &mut TurnMetrics,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<()> {
        match signal {
            ModelSignal::TextDelta(delta) => {
                metrics.text_delta_count += 1;
                metrics.text_delta_bytes += delta.len();
                metrics.append_output(delta);
                self.context.append_buf(delta);
                self.view_bus
                    .broadcast(AgentViewEvent::TextDelta(delta.clone()));
                self.refresh_usage(metrics);
            }
            ModelSignal::Reasoning(item) => {
                self.merge_text_delta();

                let message = Message::Reasoning(item.clone());
                metrics.push_output(message.clone());
                self.context.histories_mut().push(message);
                self.refresh_usage(metrics);
            }
            ModelSignal::Search(search) => {
                self.merge_text_delta();

                if search.status() != SearchStatus::Running {
                    let message = Message::Search(search.clone());
                    metrics.push_output(message.clone());
                    self.context.histories_mut().push(message);
                    self.refresh_usage(metrics);
                }

                self.view_bus
                    .broadcast(AgentViewEvent::Search(search.into()));
            }
            ModelSignal::ToolCallStarted(call) => {
                metrics.tool_call_count += 1;
                self.merge_text_delta();

                let arguments = serde_json::to_string(call.arguments())?;
                let message = Message::ToolCall {
                    call_id: call.id().as_str().to_owned(),
                    name: call.name().to_owned(),
                    arguments,
                };

                metrics.push_output(message.clone());
                self.context.histories_mut().push(message);
                self.refresh_usage(metrics);

                self.view_bus
                    .broadcast(AgentViewEvent::Tool(self.tool.present_running(call)));
                batch.push(call.clone());
            }
            ModelSignal::ToolCallCompleted(result) => {
                self.merge_text_delta();

                let message = Message::ToolCallResult {
                    call_id: result.id().as_str().to_owned(),
                    output: result.clone().into_provider_output(),
                    summary: result.summary().cloned(),
                    images: result.images().to_vec(),
                };

                metrics.push_output(message.clone());
                self.context.histories_mut().push(message);
                self.refresh_usage(metrics);

                self.prepare_provider_context(metrics, cancellation).await;
            }
            ModelSignal::Completed { reason, usage } => {
                self.refresh_output_tokens(metrics);
                metrics.set_usage(*usage);
                metrics.finish_request();
                metrics.completion_reason = match reason {
                    CompletedReason::NeedCall => "needs_tool_call",
                    CompletedReason::Final => "final",
                };
                self.merge_text_delta();

                if let Some(usage) = usage {
                    // The provider just measured this exact context. Anchor the
                    // display and the archived count to it; only messages
                    // appended after this point are estimated locally.
                    self.set_authoritative(usage.input_tokens.saturating_add(usage.output_tokens));
                    self.refresh_token_count(metrics.total_tokens);
                    self.broadcast_session_usage(*usage);
                }

                if !self
                    .execute_response_batch(batch, metrics, cancellation)
                    .await
                {
                    return Ok(());
                }

                self.view_bus.broadcast(AgentViewEvent::Completed);

                let final_answer = matches!(reason, CompletedReason::Final);
                if !final_answer {
                    self.turn = NextTurn::Continue;
                } else {
                    self.context
                        .complete_turn(self.tool_summary_turn_interval, &self.tool);
                }

                if final_answer {
                    let count = self.auto_compact(metrics).await;
                    self.broadcast_token_count(count, metrics.total_tokens);
                } else {
                    self.refresh_token_count(metrics.total_tokens);
                }
            }
            ModelSignal::Unsupported => {
                metrics.unsupported_signal_count += 1;
            }
        }

        Ok(())
    }

    fn finish_interrupted(&mut self, metrics: &mut TurnMetrics) {
        self.merge_text_delta();
        metrics.completion_reason = "interrupted";

        self.view_bus
            .broadcast(AgentViewEvent::Err("Interrupted by user".to_owned()));
        self.view_bus.broadcast(AgentViewEvent::Completed);
        self.settle_request(metrics);

        tracing::info!(event = "agent.turn.interrupted");
    }

    pub async fn continue_turn(
        &mut self,
        prompt: impl Into<UserInput>,
        cancellation: CancellationToken,
    ) -> anyhow::Result<()> {
        self.continue_turn_with_persistence(prompt.into(), cancellation, false)
            .await
    }

    pub(super) async fn continue_turn_with_persistence(
        &mut self,
        prompt: UserInput,
        cancellation: CancellationToken,
        archive_after_turn: bool,
    ) -> anyhow::Result<()> {
        let turn_id = Uuid::now_v7();
        let started = Instant::now();
        let span = tracing::info_span!("agent.turn", turn_id = %turn_id);

        self.view_bus.broadcast(AgentViewEvent::TurnStart);
        if let Some(ctx) = &self.ctx {
            ctx.emit(&AgentTurnStarted(TurnLifecycleEvent {
                session_id: self.context.id(),
            }));
        }

        let result = async {
            tracing::info!(event = "agent.turn.started");

            let result = self.run_turn(prompt, &cancellation).await;
            match &result {
                Ok(metrics) => tracing::info!(
                    event = "agent.turn.completed",
                    provider_request_count = metrics.provider_requests,
                    text_delta_count = metrics.text_delta_count,
                    text_delta_bytes = metrics.text_delta_bytes,
                    tool_call_count = metrics.tool_call_count,
                    unsupported_signal_count = metrics.unsupported_signal_count,
                    total_tokens = metrics.total_tokens,
                    completion_reason = metrics.completion_reason,
                    duration_ms = started.elapsed().as_millis() as u64
                ),
                Err(_) => tracing::error!(
                    event = "agent.turn.failed",
                    operation = "continue_turn",
                    error_class = "agent_turn_error",
                    duration_ms = started.elapsed().as_millis() as u64
                ),
            }

            result
        }
        .instrument(span)
        .await;

        if archive_after_turn {
            self.save_session("turn_finished").await;
        }

        // Only a turn that ran to a final answer is worth summarising; one that
        // failed already reported why.
        let (completed, error) = match &result {
            Ok(metrics) => (metrics.completion_reason == "final", None),
            Err(error) => (false, Some(error.to_string())),
        };

        if let Some(ctx) = &self.ctx {
            ctx.emit(&AgentTurnFinished(TurnFinishedEvent {
                session_id: self.context.id(),
                completed,
                error: error.clone(),
            }));
        }

        self.broadcast_context_breakdown();
        self.view_bus
            .broadcast(AgentViewEvent::TurnFinished { completed, error });

        result.map(|_| ())
    }

    async fn run_turn(
        &mut self,
        prompt: UserInput,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<TurnMetrics> {
        self.turn = NextTurn::Prompt(prompt);
        let mut metrics = TurnMetrics::new();

        loop {
            if matches!(self.turn, NextTurn::Stop) {
                return Ok(metrics);
            }
            if self
                .max_requests
                .is_some_and(|limit| metrics.provider_requests >= limit)
            {
                tracing::info!(
                    event = "agent.turn.max_requests_reached",
                    provider_request_count = metrics.provider_requests,
                );
                return Ok(metrics);
            }

            self.next_turn(&mut metrics, cancellation).await?
        }
    }

    async fn next_turn(
        &mut self,
        metrics: &mut TurnMetrics,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<()> {
        match &self.turn {
            NextTurn::Prompt(prompt) => {
                self.append_prompt(prompt.clone());
            }
            NextTurn::Continue => {}
            NextTurn::Stop => return Ok(()),
        }

        self.turn = NextTurn::Stop;

        self.context.prepare_buf();

        metrics.provider_requests += 1;
        let request_index = metrics.provider_requests;
        let request_started = Instant::now();
        tracing::info!(
            event = "agent.provider_request.started",
            request_index,
            message_count = self.context.histories().len()
        );

        let mut attempt = 1;

        loop {
            match self.attempt_request(metrics, cancellation).await? {
                RequestAttempt::Completed => {
                    tracing::info!(
                        event = "agent.provider_request.completed",
                        request_index,
                        attempt,
                        duration_ms = request_started.elapsed().as_millis() as u64
                    );

                    let report = StepReport {
                        request_index,
                        total_tokens: metrics.total_tokens,
                        usage: metrics.usage,
                        duration_ms: request_started.elapsed().as_millis() as u64,
                    };

                    self.report_step(report).await;

                    return Ok(());
                }
                RequestAttempt::Interrupted => {
                    self.finish_interrupted(metrics);
                    return Ok(());
                }
                RequestAttempt::Retry {
                    error,
                    error_class,
                    had_output,
                } => {
                    // Preserve partial text and tool results before the next
                    // attempt builds a fresh provider-facing message list.
                    self.merge_text_delta();
                    if had_output {
                        self.view_bus.broadcast(AgentViewEvent::Completed);
                    }

                    self.view_bus
                        .broadcast(AgentViewEvent::Err(error.to_string()));

                    if attempt == STREAM_MAX_ATTEMPTS {
                        tracing::error!(
                            event = "agent.provider_request.exhausted",
                            request_index,
                            attempt,
                            error_class,
                            error = error.to_string(),
                            duration_ms = request_started.elapsed().as_millis() as u64
                        );

                        return Err(error);
                    }

                    let delay = stream_retry_delay(attempt);
                    tracing::warn!(
                        event = "agent.provider_request.retrying",
                        request_index,
                        attempt,
                        max_attempts = STREAM_MAX_ATTEMPTS,
                        delay_ms = delay.as_millis() as u64,
                        error_class,
                        error = error.to_string(),
                    );

                    tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => {
                            self.finish_interrupted(metrics);
                            return Ok(());
                        }
                        _ = tokio::time::sleep(delay) => {}
                    }

                    attempt += 1;
                }
            }
        }
    }
}

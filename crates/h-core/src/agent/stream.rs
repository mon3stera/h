//! Provider requests: opening the stream through the pre-request
//! waterfall, driving one attempt to its outcome, the retry backoff, and
//! the post-step report.

use std::{sync::Arc, time::Duration};

use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use super::{
    Agent, AgentPostStep, AgentPreRequest,
    metrics::{ResponseBatch, TurnMetrics},
};
use crate::{
    context::Message,
    event::ModelSignal,
    model::{Model, ModelEventStream},
    pipeline::StepReport,
};

/// How many times a provider request is attempted before giving up.
pub(super) const STREAM_MAX_ATTEMPTS: u32 = 4;

const STREAM_RETRY_BASE_DELAY: Duration = Duration::from_millis(150);

/// The wait after a failed attempt, doubling each time: 150ms, 300ms, 600ms.
pub(super) fn stream_retry_delay(attempt: u32) -> Duration {
    STREAM_RETRY_BASE_DELAY * 2_u32.pow(attempt.saturating_sub(1))
}

pub(super) enum RequestAttempt {
    Completed,
    Interrupted,
    Retry {
        error: anyhow::Error,
        error_class: &'static str,
        had_output: bool,
    },
}

impl<P> Agent<P>
where
    P: Model,
{
    /// Opens the provider stream through the [`AgentPreRequest`] waterfall:
    /// registered middlewares may rewrite `messages` before the built-in
    /// behavior opens the stream, observe it, or veto the request.
    pub(super) async fn open_stream(
        &self,
        messages: Vec<Message>,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<Option<ModelEventStream>> {
        let provider = Arc::clone(&self.provider);
        let cancellation = cancellation.clone();

        let open = move |messages: Vec<Message>| {
            let provider = Arc::clone(&provider);
            let cancellation = cancellation.clone();

            async move {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => Ok(None),
                    opened = provider.stream(&messages) => opened.map(Some),
                }
            }
        };

        match &self.ctx {
            Some(ctx) => ctx.waterfall::<AgentPreRequest, _, _>(messages, open).await,
            None => open(messages).await,
        }
    }

    pub(super) async fn attempt_request(
        &mut self,
        metrics: &mut TurnMetrics,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<RequestAttempt> {
        self.sync_expanded_tools()?;
        if !self.prepare_provider_context(metrics, cancellation).await {
            return Ok(RequestAttempt::Interrupted);
        }

        let projection = self.project_context(false);
        self.broadcast_projected_breakdown(&projection);
        let messages = projection.messages;
        let input_tokens = self.estimate_request_tokens(&messages);
        let mut stream = match self.open_stream(messages, cancellation).await {
            Ok(Some(stream)) => stream,
            Ok(None) => return Ok(RequestAttempt::Interrupted),
            Err(error) => {
                return Ok(RequestAttempt::Retry {
                    error,
                    error_class: "provider_stream_open_error",
                    had_output: false,
                });
            }
        };

        metrics.start_request(input_tokens);
        self.refresh_token_count(metrics.total_tokens);

        let mut had_output = false;
        let mut batch = ResponseBatch::default();

        loop {
            let event = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    self.execute_response_batch(&mut batch, metrics, cancellation).await;
                    self.settle_request(metrics);
                    return Ok(RequestAttempt::Interrupted);
                }
                event = stream.next() => event,
            };

            match event {
                Some(Ok(signal)) => {
                    if cancellation.is_cancelled() {
                        self.execute_response_batch(&mut batch, metrics, cancellation)
                            .await;
                        self.settle_request(metrics);
                        return Ok(RequestAttempt::Interrupted);
                    }

                    let completed = matches!(&signal, ModelSignal::Completed { .. });
                    had_output |= !matches!(&signal, ModelSignal::Unsupported);

                    if let Err(error) = self
                        .handle_signal(&signal, &mut batch, metrics, cancellation)
                        .await
                    {
                        if !self
                            .execute_response_batch(&mut batch, metrics, cancellation)
                            .await
                        {
                            self.settle_request(metrics);
                            return Ok(RequestAttempt::Interrupted);
                        }

                        self.settle_request(metrics);
                        return Err(error);
                    }

                    if cancellation.is_cancelled() {
                        self.settle_request(metrics);
                        return Ok(RequestAttempt::Interrupted);
                    }

                    if completed {
                        self.settle_request(metrics);
                        return Ok(RequestAttempt::Completed);
                    }
                }
                Some(Err(error)) => {
                    if !self
                        .execute_response_batch(&mut batch, metrics, cancellation)
                        .await
                    {
                        self.settle_request(metrics);
                        return Ok(RequestAttempt::Interrupted);
                    }

                    self.settle_request(metrics);
                    return Ok(RequestAttempt::Retry {
                        error,
                        error_class: "provider_stream_error",
                        had_output,
                    });
                }
                None => {
                    if !self
                        .execute_response_batch(&mut batch, metrics, cancellation)
                        .await
                    {
                        self.settle_request(metrics);
                        return Ok(RequestAttempt::Interrupted);
                    }

                    self.settle_request(metrics);
                    return Ok(RequestAttempt::Retry {
                        error: anyhow::anyhow!("provider stream ended before response.completed"),
                        error_class: "provider_stream_eof",
                        had_output,
                    });
                }
            }
        }
    }

    /// Emits a settled request through the [`AgentPostStep`] waterfall. The
    /// built-in behavior is a no-op; observers see the report on the way down.
    pub(super) async fn report_step(&self, report: StepReport) {
        let settle = |report: StepReport| async move {
            let _ = report;
        };

        match &self.ctx {
            Some(ctx) => ctx.waterfall::<AgentPostStep, _, _>(report, settle).await,
            None => settle(report).await,
        }
    }
}

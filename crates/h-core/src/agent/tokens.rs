//! Context token accounting: local estimates anchored on the provider's
//! authoritative measurement, and the usage broadcasts to the view.

use super::{Agent, metrics::TurnMetrics};
use crate::{
    context::Message,
    event::{AgentViewEvent, ContextBreakdown, Usage},
    model::Model,
    pipeline::ContextProjection,
};

/// The provider's exact measurement of the context at the moment its last
/// response finished. `messages` is the provider projection length that count
/// was measured at; anything appended since is estimated locally on top.
pub(super) struct AuthoritativeSnapshot {
    tokens: usize,
    messages: usize,
    generation: u64,
}

impl<P> Agent<P>
where
    P: Model,
{
    pub(super) fn estimate_request_tokens(&self, messages: &[Message]) -> Option<usize> {
        match self.provider.estimate_request_tokens(messages) {
            Ok(count) => count,
            Err(error) => {
                tracing::warn!(
                    event = "provider.request_token_estimate.failed",
                    error_class = "tokenizer_error",
                    error = error.to_string(),
                );
                None
            }
        }
    }

    /// The current context size: the provider's last exact measurement plus a
    /// local estimate of everything appended since. Without a measurement the
    /// whole context is estimated locally, which is also the fallback when the
    /// tail cannot be counted.
    pub(super) fn count_context_tokens(&self) -> Option<usize> {
        let messages = self.projected_messages(true);
        let generation = self.projection_generation();
        match &self.authoritative {
            Some(snapshot)
                if snapshot.generation == generation && messages.len() >= snapshot.messages =>
            {
                let tail = &messages[snapshot.messages..];
                if tail.is_empty() {
                    return Some(snapshot.tokens);
                }
                match self.provider.estimate_output_tokens(tail) {
                    // Output estimation serializes content without tool
                    // schemas, so it measures only what the base missed.
                    Ok(Some(delta)) => Some(snapshot.tokens.saturating_add(delta)),
                    _ => self.estimate_request_tokens(&messages),
                }
            }
            _ => self.estimate_request_tokens(&messages),
        }
    }

    /// Recount the projected context at request/turn boundaries, not on each
    /// streamed delta. The lightweight total in the footer still updates live.
    pub(super) fn broadcast_context_breakdown(&self) {
        if self.report_context_breakdown {
            self.broadcast_projected_breakdown(&self.project_context(true));
        }
    }

    pub(super) fn broadcast_projected_breakdown(&self, projection: &ContextProjection) {
        if self.report_context_breakdown {
            self.view_bus.broadcast(AgentViewEvent::ContextBreakdown(
                self.estimate_context_breakdown(projection),
            ));
        }
    }

    fn estimate_context_breakdown(&self, projection: &ContextProjection) -> Option<ContextBreakdown> {
        let tools_and_framing = self.estimate_request_tokens(&[])?;
        // OpenAI's output estimator counts only items; Anthropic's also counts
        // a fixed request envelope. Charge the envelope once, in the empty
        // request estimate above, not once per category.
        let baseline = self.provider.estimate_output_tokens(&[]).ok()??;
        let mut system = Vec::new();
        let mut memory = Vec::new();
        let mut compartments = Vec::new();
        let mut compaction = Vec::new();
        let mut conversation = Vec::new();
        let mut tool_history = Vec::new();

        for (index, message) in projection.messages.iter().enumerate() {
            let bucket = if projection.memory.contains(&index) {
                &mut memory
            } else if projection.compartments.contains(&index) {
                &mut compartments
            } else {
                match message {
                    Message::System(_) => &mut system,
                    Message::Compaction(_) => &mut compaction,
                    Message::User(_) | Message::Assistant(_) | Message::Reasoning(_) => {
                        &mut conversation
                    }
                    Message::Search(_) | Message::ToolCall { .. } | Message::ToolCallResult { .. } => {
                        &mut tool_history
                    }
                }
            };
            bucket.push(message.clone());
        }

        let count = |messages: &[Message]| {
            if messages.is_empty() {
                return Some(0);
            }
            self.provider
                .estimate_output_tokens(messages)
                .ok()?
                .map(|tokens| tokens.saturating_sub(baseline))
        };

        Some(ContextBreakdown {
            system_prompt: count(&system)?,
            memory: count(&memory)?,
            compartments: count(&compartments)?,
            provider_compaction: count(&compaction)?,
            conversation: count(&conversation)?,
            tool_history: count(&tool_history)?,
            tools_and_framing,
        })
    }

    /// Folds one reported request into the session totals and broadcasts the
    /// running session-wide accounting to the view.
    pub(super) fn broadcast_session_usage(&mut self, usage: Usage) {
        self.context.add_session_usage(usage);
        let totals = self.context.session_totals();

        self.view_bus.broadcast(AgentViewEvent::SessionUsage {
            input_tokens: totals.input_tokens,
            output_tokens: totals.output_tokens,
            cached_tokens: totals.cached_tokens,
            cache_write_tokens: totals.cache_write_tokens,
        });
    }

    /// Records the provider's exact context size at the current projection
    /// length, so later counts measure only the messages appended after it.
    pub(super) fn set_authoritative(&mut self, tokens: usize) {
        let messages = self.projected_messages(false).len();
        let generation = self.projection_generation();
        self.authoritative = Some(AuthoritativeSnapshot {
            tokens,
            messages,
            generation,
        });

        tracing::info!(event = "context.usage.authoritative", tokens, messages,);
    }

    /// Drops the measured base when the projection below it changes shape
    /// (compaction), so counts do not keep charging for content that is gone.
    pub(super) fn clear_authoritative(&mut self) {
        self.authoritative = None;
    }

    pub(super) fn refresh_output_tokens(&self, metrics: &mut TurnMetrics) {
        let Some(output) = metrics.output() else {
            return;
        };
        let tokens = match self.provider.estimate_output_tokens(&output) {
            Ok(tokens) => tokens,
            Err(error) => {
                tracing::warn!(
                    event = "provider.output_token_estimate.failed",
                    error_class = "tokenizer_error",
                    error = error.to_string(),
                );
                None
            }
        };

        metrics.set_output_tokens(tokens);
    }

    pub(super) fn broadcast_token_count(&mut self, count: Option<usize>, turn: Option<usize>) {
        self.context.set_token_count(count);
        self.view_bus.broadcast(AgentViewEvent::TokenUsage {
            context: count,
            turn,
        });
    }

    pub(super) fn refresh_token_count(&mut self, turn: Option<usize>) {
        let count = self.count_context_tokens();
        self.broadcast_token_count(count, turn);
    }

    pub(super) fn refresh_usage(&mut self, metrics: &mut TurnMetrics) {
        self.refresh_output_tokens(metrics);
        self.refresh_token_count(metrics.total_tokens);
    }

    pub(super) fn settle_request(&mut self, metrics: &mut TurnMetrics) {
        self.refresh_output_tokens(metrics);
        metrics.finish_request();
        self.refresh_token_count(metrics.total_tokens);
    }
}

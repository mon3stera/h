//! Context token accounting: local estimates anchored on the provider's
//! authoritative measurement, and the usage broadcasts to the view.

use super::{Agent, metrics::TurnMetrics};
use crate::{
    context::Message,
    event::{AgentViewEvent, Usage},
    provider::Provider,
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
    P: Provider,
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

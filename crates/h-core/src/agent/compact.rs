//! Context compaction: plugin-extensible compaction via [`AgentCompact`],
//! built-in provider-side compaction fallback, and provider context
//! preparation.

use tokio_util::sync::CancellationToken;

use super::{Agent, metrics::TurnMetrics};
use crate::{
    event::AgentViewEvent,
    model::Model,
    pipeline::{AgentCompact, CompactInput, CompactOutcome, CompactTrigger},
};

impl<P> Agent<P>
where
    P: Model,
{
    async fn dispatch_compact(
        &self,
        trigger: CompactTrigger,
        context_tokens: usize,
    ) -> anyhow::Result<CompactOutcome> {
        let Some(ctx) = &self.ctx else {
            return Ok(CompactOutcome::Fallback);
        };

        let input = CompactInput {
            session_id: self.context.id(),
            trigger,
            context_tokens,
            context_window: self.context_window,
            canonical: self.context.histories().to_vec(),
        };

        ctx.waterfall::<AgentCompact, _, _>(input, |_| async { Ok(CompactOutcome::Fallback) })
            .await
    }

    pub(super) async fn compact_context(&mut self) -> anyhow::Result<CompactOutcome> {
        let current = self.count_context_tokens().unwrap_or(0);
        match self
            .dispatch_compact(CompactTrigger::Manual, current)
            .await?
        {
            CompactOutcome::Fallback => self.compact_context_builtin().await,
            outcome @ CompactOutcome::Applied { .. } => {
                self.clear_authoritative();
                Ok(outcome)
            }
            outcome => Ok(outcome),
        }
    }

    async fn compact_context_builtin(&mut self) -> anyhow::Result<CompactOutcome> {
        let input = self.context.compaction_input();
        if input.is_empty() {
            return Ok(CompactOutcome::Empty);
        }

        let Some(compaction) = self.provider.compact(&input).await? else {
            return Ok(CompactOutcome::Unsupported);
        };
        let total_tokens = compaction.total_tokens();

        self.context.apply_compaction(compaction);
        // The projection below the measured base was replaced, so the base no
        // longer describes the current context; fall back to local estimates.
        self.clear_authoritative();
        Ok(CompactOutcome::Applied {
            total_tokens,
            notice: None,
        })
    }

    pub(super) async fn auto_compact(&mut self, metrics: &mut TurnMetrics) -> Option<usize> {
        let before = self.count_context_tokens();
        self.context.set_token_count(before);

        if !self.compact_available {
            return before;
        }

        let before = before?;

        if self.ctx.is_some() {
            match self.dispatch_compact(CompactTrigger::Auto, before).await {
                Ok(CompactOutcome::Fallback) => {}
                Ok(CompactOutcome::Applied {
                    total_tokens,
                    notice,
                }) => {
                    self.clear_authoritative();
                    metrics.add_tokens(total_tokens);
                    let after = self.count_context_tokens();
                    self.context.set_token_count(after);
                    self.view_bus.broadcast(match notice {
                        Some(message) => AgentViewEvent::Notice(message),
                        None => AgentViewEvent::ContextCompacted,
                    });

                    tracing::info!(
                        event = "context.auto_compact.completed",
                        method = "plugin",
                        before_tokens = before,
                        after_tokens = after,
                    );

                    return after;
                }
                Ok(CompactOutcome::Scheduled | CompactOutcome::Empty) => {
                    return Some(before);
                }
                Ok(CompactOutcome::Unsupported) => {
                    self.compact_available = false;
                    return Some(before);
                }
                Err(error) => {
                    tracing::warn!(
                        event = "context.auto_compact.failed",
                        error_class = "plugin_compact_error",
                        error = error.to_string(),
                        context_tokens = before,
                    );
                    return Some(before);
                }
            }
        }

        self.auto_compact_builtin(before, metrics).await
    }

    async fn auto_compact_builtin(
        &mut self,
        before: usize,
        metrics: &mut TurnMetrics,
    ) -> Option<usize> {
        if before < self.auto_compact_token_limit {
            return Some(before);
        }

        let tools_compacted = self.context.compact_tool_outputs(&self.tool);
        if tools_compacted {
            // Frozen outputs shrank the projection below the measured base.
            self.clear_authoritative();
        }
        let after_tool_compaction = self.count_context_tokens();
        self.context.set_token_count(after_tool_compaction);

        if tools_compacted {
            tracing::info!(
                event = "context.auto_compact.completed",
                method = "tool_output",
                before_tokens = before,
                after_tokens = after_tool_compaction,
            );
        }

        let after_tool_compaction = after_tool_compaction?;
        if after_tool_compaction < self.auto_compact_token_limit {
            return Some(after_tool_compaction);
        }

        match self.compact_context_builtin().await {
            Ok(CompactOutcome::Applied { total_tokens, .. }) => {
                metrics.add_tokens(total_tokens);
                let after = self.count_context_tokens();
                self.context.set_token_count(after);
                self.view_bus.broadcast(AgentViewEvent::ContextCompacted);

                tracing::info!(
                    event = "context.auto_compact.completed",
                    method = "provider",
                    before_tokens = before,
                    after_tokens = after,
                );

                after
            }
            Ok(CompactOutcome::Scheduled | CompactOutcome::Empty | CompactOutcome::Fallback) => {
                tracing::info!(
                    event = "context.auto_compact.skipped",
                    reason = "empty_history",
                    context_tokens = after_tool_compaction,
                );

                Some(after_tool_compaction)
            }
            Ok(CompactOutcome::Unsupported) => {
                self.compact_available = false;
                tracing::warn!(
                    event = "context.auto_compact.disabled",
                    reason = "provider_unsupported",
                    context_tokens = after_tool_compaction,
                );

                Some(after_tool_compaction)
            }
            Err(error) => {
                tracing::warn!(
                    event = "context.auto_compact.failed",
                    error_class = "provider_compact_error",
                    error = error.to_string(),
                    context_tokens = after_tool_compaction,
                );

                Some(after_tool_compaction)
            }
        }
    }

    pub(super) async fn prepare_provider_context(
        &mut self,
        metrics: &mut TurnMetrics,
        cancellation: &CancellationToken,
    ) -> bool {
        let count = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return false,
            count = self.auto_compact(metrics) => count,
        };
        self.broadcast_token_count(count, metrics.total_tokens);

        true
    }
}

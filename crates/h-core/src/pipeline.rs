//! Typed extension points around the agent loop.
//!
//! The loop owns the core behaviors — opening a provider stream, executing a
//! tool call, compacting context, handling plugin commands — and offers each
//! as the innermost fallback of a chorda waterfall ([`chorda::Pipeline`] marker
//! types), alongside lifecycle events ([`chorda::Event`]) and an optional
//! synchronous [`ContextProjector`] service.
//!
//! The agent only dispatches when it was given a kernel context with
//! [`Agent::with_kernel_ctx`]; without one it runs its built-in behaviors
//! directly.

use std::{ops::Range, sync::Arc};

use crate::command::Command;
use crate::context::Message;
use crate::event::Usage;
use crate::model::ModelEventStream;
use crate::tool::{ToolCall, ToolCallResult};

chorda::pipelines! {
    /// Wrapped around every provider stream open. `Input` is the request the
    /// context produced; middlewares may rewrite it (inject, trim, redact) before
    /// calling `next`, observe the final list, or veto the request by resolving
    /// without calling `next`. The built-in behavior opens the stream; `Ok(None)`
    /// means the cancellation token fired first.
    pub AgentPreRequest: Vec<Message> => anyhow::Result<Option<ModelEventStream>>
        = "h/agent/pre-request";

    /// Wrapped around every tool call. `Input` is the call the model requested;
    /// middlewares may deny it (resolve with a failure result without calling
    /// `next`), rewrite its arguments, or observe and annotate the result. The
    /// built-in behavior executes the tool against its registry entry.
    pub AgentToolGate: ToolCall => ToolCallResult
        = "h/agent/tool-gate";

    /// Emitted after each provider request completes within a turn. A pure
    /// observation point: the built-in behavior is a no-op, so middlewares call
    /// `next` and inspect the report on the way down.
    pub AgentPostStep: StepReport => ()
        = "h/agent/post-step";

    /// Wrapped around automatic and manual context compaction. Middlewares may
    /// take over compaction (e.g., async compartment compaction) by returning
    /// `Ok(CompactOutcome::Applied | Scheduled | Empty | Unsupported)` without
    /// calling `next`, or call `next` to let the built-in provider compaction
    /// run (`Ok(CompactOutcome::Fallback)`).
    pub AgentCompact: CompactInput => anyhow::Result<CompactOutcome>
        = "h/agent/compact";

    /// Dispatches plugin-handled slash commands (such as `/dream`). The
    /// built-in fallback returns `Ok(false)` (unhandled); a plugin handles the
    /// command and returns `Ok(true)`.
    pub AgentPluginCommand: PluginCommandInput => anyhow::Result<bool>
        = "h/agent/plugin-command";
}

chorda::events! {
    /// Fired when the agent binds to a session (on initial startup, `/clear`,
    /// `/fork`, or `--resume`).
    pub AgentSessionBound: SessionBoundEvent => () = "h/agent/session-bound";

    /// Fired when a user turn begins.
    pub AgentTurnStarted: TurnLifecycleEvent => () = "h/agent/turn-started";

    /// Fired when a user turn ends (completed, failed, or interrupted).
    pub AgentTurnFinished: TurnFinishedEvent => () = "h/agent/turn-finished";

    /// Fired when the agent loop finishes running and the session becomes
    /// inactive.
    pub AgentSessionClosed: SessionClosedEvent => () = "h/agent/session-closed";
}

/// A snapshot of one settled provider request, handed to [`AgentPostStep`].
#[derive(Debug, Clone)]
pub struct StepReport {
    /// 1-based index of this provider request within the current turn.
    pub request_index: usize,
    /// The locally tracked context size after the request settled, when known.
    pub total_tokens: Option<usize>,
    /// The usage the provider reported for this request, when it did.
    pub usage: Option<Usage>,
    /// Wall-clock duration of the whole turn so far, including retries.
    pub duration_ms: u64,
}

/// Whether compaction was triggered automatically or explicitly via `/compact`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactTrigger {
    Auto,
    Manual,
}

/// Payload handed to [`AgentCompact`] middlewares.
#[derive(Debug, Clone)]
pub struct CompactInput {
    pub session_id: String,
    pub trigger: CompactTrigger,
    pub context_tokens: usize,
    pub context_window: usize,
    pub canonical: Vec<Message>,
}

/// Result of an [`AgentCompact`] dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactOutcome {
    /// Compaction mutated the active context window (refresh token count and
    /// notify the view). When `notice` is `Some`, the agent broadcasts it as an
    /// [`AgentViewEvent::Notice`](crate::event::AgentViewEvent::Notice) instead
    /// of the generic `ContextCompacted` notice.
    Applied {
        total_tokens: Option<usize>,
        notice: Option<String>,
    },
    /// Background compaction was started asynchronously; no context swap yet.
    Scheduled,
    /// Nothing needed to be compacted.
    Empty,
    /// Compaction is unsupported for the current provider/configuration.
    Unsupported,
    /// Innermost fallback sentinel telling `Agent` to run its built-in
    /// synchronous provider compaction.
    Fallback,
}

/// Payload handed to [`AgentPluginCommand`].
#[derive(Debug, Clone)]
pub struct PluginCommandInput {
    pub session_id: String,
    pub command: Command,
}

/// Payload of [`AgentSessionBound`].
#[derive(Debug, Clone)]
pub struct SessionBoundEvent {
    pub session_id: String,
    pub resumed: bool,
}

/// Payload of [`AgentTurnStarted`].
#[derive(Debug, Clone)]
pub struct TurnLifecycleEvent {
    pub session_id: String,
}

/// Payload of [`AgentTurnFinished`].
#[derive(Debug, Clone)]
pub struct TurnFinishedEvent {
    pub session_id: String,
    pub completed: bool,
    pub error: Option<String>,
}

/// Payload of [`AgentSessionClosed`].
#[derive(Debug, Clone)]
pub struct SessionClosedEvent {
    pub session_id: String,
}

/// Optional synchronous chorda service registered by a context-management
/// plugin to project canonical session history into the provider-facing
/// message list.
///
/// Both token estimation (`count_context_tokens`) and provider requests
/// (`open_stream`) read through this projector so they always agree on the
/// exact context window shape.
pub trait ContextProjector: Send + Sync + 'static {
    /// Projects `canonical` history for `session_id` into the provider-facing
    /// messages. `streaming_buf` is `Some` when estimating tokens mid-stream
    /// before the assistant buffer flushes.
    fn project(
        &self,
        session_id: &str,
        canonical: &[Message],
        streaming_buf: Option<&str>,
    ) -> Vec<Message>;

    /// The same projection with the positions of any injected memory and
    /// compartment messages. Projectors without these injections can use the
    /// default; the agent classifies the other messages by their native type.
    fn project_with_sources(
        &self,
        session_id: &str,
        canonical: &[Message],
        streaming_buf: Option<&str>,
    ) -> ContextProjection {
        ContextProjection::from(self.project(session_id, canonical, streaming_buf))
    }

    /// Persists any session-local projection state needed to resume the fork.
    /// Called before the fork is published or bound. Stateless projectors
    /// need no copy; the source session must remain usable on failure.
    fn fork_session(
        &self,
        _source_id: &str,
        _fork_id: &str,
        _canonical: &[Message],
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Monotonic counter incremented whenever the projection shape changes
    /// (for example after a paragraph reduction or a compartment swap).
    /// `Agent` invalidates its authoritative token snapshot when this changes.
    fn generation(&self) -> u64;
}

/// Provider-facing messages with provenance for the two injected segments.
/// The ranges index `messages` and refer only to the active projection.
pub struct ContextProjection {
    pub messages: Vec<Message>,
    pub memory: Range<usize>,
    pub compartments: Range<usize>,
}

impl From<Vec<Message>> for ContextProjection {
    fn from(messages: Vec<Message>) -> Self {
        Self {
            messages,
            memory: 0..0,
            compartments: 0..0,
        }
    }
}

/// Chorda service wrapper around [`ContextProjector`].
#[derive(Clone)]
pub struct ContextProjectorService(pub Arc<dyn ContextProjector>);

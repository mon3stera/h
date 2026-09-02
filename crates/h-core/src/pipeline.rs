//! Typed extension points around the agent loop.
//!
//! The loop owns the core behaviors — opening a provider stream, executing a
//! tool call — and offers each as the innermost fallback of a chorda waterfall
//! ([`chorda::Pipeline`] marker types). Plugins register middlewares against
//! these markers to rewrite payloads flowing down the chain, veto or annotate
//! results flowing back out, or observe steps.
//!
//! The agent only dispatches when it was given a kernel context with
//! [`Agent::with_kernel_ctx`]; without one it runs its built-in behaviors
//! directly.

use crate::context::Message;
use crate::event::Usage;
use crate::provider::ProviderEventStream;
use crate::tool::{ToolCall, ToolCallResult};
use chorda::Pipeline;

/// Wrapped around every provider stream open. `Input` is the request the
/// context produced; middlewares may rewrite it (inject, trim, redact) before
/// calling `next`, observe the final list, or veto the request by resolving
/// without calling `next`. The built-in behavior opens the stream; `Ok(None)`
/// means the cancellation token fired first.
pub struct AgentPreRequest;

impl Pipeline for AgentPreRequest {
    type Input = Vec<Message>;

    type Output = anyhow::Result<Option<ProviderEventStream>>;

    const NAME: &'static str = "h/agent/pre-request";
}

/// Wrapped around every tool call. `Input` is the call the model requested;
/// middlewares may deny it (resolve with a failure result without calling
/// `next`), rewrite its arguments, or observe and annotate the result. The
/// built-in behavior executes the tool against its registry entry.
pub struct AgentToolGate;

impl Pipeline for AgentToolGate {
    type Input = ToolCall;

    type Output = ToolCallResult;

    const NAME: &'static str = "h/agent/tool-gate";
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

/// Emitted after each provider request completes within a turn. A pure
/// observation point: the built-in behavior is a no-op, so middlewares call
/// `next` and inspect the report on the way down.
pub struct AgentPostStep;

impl Pipeline for AgentPostStep {
    type Input = StepReport;

    type Output = ();

    const NAME: &'static str = "h/agent/post-step";
}

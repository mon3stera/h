use std::{pin::Pin, sync::Arc};

use futures::Stream;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{
    agent::Agent,
    context::Message,
    event::{AgentViewEvent, ProviderSignal},
    tool::{ToolDefinition, ToolSink},
};

pub mod anthropic;
pub mod openai;
mod schema;

pub type ProviderEventStream = Pin<Box<dyn Stream<Item = anyhow::Result<ProviderSignal>> + Send>>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Compaction {
    state: Vec<u8>,
    /// Locally estimated tokens used by the compaction request and response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    total_tokens: Option<usize>,
}

impl Compaction {
    pub fn new(state: Vec<u8>, total_tokens: Option<usize>) -> Self {
        Self {
            state,
            total_tokens,
        }
    }

    pub fn state(&self) -> &[u8] {
        &self.state
    }

    pub fn total_tokens(&self) -> Option<usize> {
        self.total_tokens
    }
}

/// Output of a standalone, tool-free completion request (used by plugins such
/// as context organizers).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completion {
    pub text: String,
    pub total_tokens: Option<usize>,
}

/// The wire protocol a provider speaks. Mirrors the `type` tag of a profile
/// config entry, so archived sessions can be matched to the profile that
/// recorded them.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    OpenAI,
    Anthropic,
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::OpenAI => "openai",
            Self::Anthropic => "anthropic",
        })
    }
}

/// What identifies the upstream a session belongs to: the request format
/// (`protocol`) and the provider (`base_url`). A resumed session must be
/// replayed under the same upstream, so its archive carries the identity it
/// was recorded under and resume rejects a mismatch.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Identity {
    pub protocol: Protocol,
    pub base_url: String,
}

impl Identity {
    /// Whether two identities address the same upstream. The protocol must
    /// match exactly; base_urls compare with a trailing slash ignored, since
    /// most servers treat it as optional.
    pub fn compatible_with(&self, other: &Identity) -> bool {
        self.protocol == other.protocol
            && self.base_url.trim_end_matches('/') == other.base_url.trim_end_matches('/')
    }
}

#[async_trait::async_trait]
pub trait Provider: Send + Sync + 'static {
    fn model(&self) -> &str;

    fn thinking_effort(&self) -> Option<&str>;

    /// The upstream this provider addresses, when it can say. `None` is for
    /// providers that cannot identify themselves (test doubles); resume only
    /// enforces the constraint when both sides report an identity.
    fn identity(&self) -> Option<Identity> {
        None
    }

    fn define_tools(&mut self, specs: Vec<ToolDefinition>) -> anyhow::Result<()>;

    /// Estimates a normal request, including provider-specific framing and tools.
    fn estimate_request_tokens(&self, _input: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(None)
    }

    /// Estimates model output without counting request-only tool definitions.
    fn estimate_output_tokens(&self, _output: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(None)
    }

    /// Replaces the supplied provider-facing history with an opaque compacted
    /// window. `None` means this provider does not support compaction.
    async fn compact(&self, _input: &[Message]) -> anyhow::Result<Option<Compaction>> {
        Ok(None)
    }

    /// Runs a standalone, tool-free text completion. `model` overrides the
    /// provider's default compact/summary model when `Some`. `None` means this
    /// provider does not support standalone completions.
    async fn complete(
        &self,
        _model: Option<&str>,
        _input: &[Message],
    ) -> anyhow::Result<Option<Completion>> {
        Ok(None)
    }

    /// Builds an isolated clone of this provider with an empty tool list for
    /// running a background sub-agent (e.g. a verifier/dreamer), optionally
    /// overriding the model. `None` means sub-agent spawning is unsupported.
    fn spawn_subagent_provider(
        &self,
        _model_override: Option<&str>,
    ) -> anyhow::Result<Option<Box<dyn Provider>>> {
        Ok(None)
    }

    /// Opens one in-flight provider request. The returned stream owns that
    /// request, so dropping it must release the connection and stop upstream
    /// work for providers whose protocol supports cancellation by disconnect.
    async fn stream(&self, input: &[Message]) -> anyhow::Result<ProviderEventStream>;
}

#[async_trait::async_trait]
impl Provider for Box<dyn Provider> {
    fn model(&self) -> &str {
        (**self).model()
    }

    fn thinking_effort(&self) -> Option<&str> {
        (**self).thinking_effort()
    }

    fn identity(&self) -> Option<Identity> {
        (**self).identity()
    }

    fn define_tools(&mut self, specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        (**self).define_tools(specs)
    }

    fn estimate_request_tokens(&self, input: &[Message]) -> anyhow::Result<Option<usize>> {
        (**self).estimate_request_tokens(input)
    }

    fn estimate_output_tokens(&self, output: &[Message]) -> anyhow::Result<Option<usize>> {
        (**self).estimate_output_tokens(output)
    }

    async fn compact(&self, input: &[Message]) -> anyhow::Result<Option<Compaction>> {
        (**self).compact(input).await
    }

    async fn complete(
        &self,
        model: Option<&str>,
        input: &[Message],
    ) -> anyhow::Result<Option<Completion>> {
        (**self).complete(model, input).await
    }

    fn spawn_subagent_provider(
        &self,
        model_override: Option<&str>,
    ) -> anyhow::Result<Option<Box<dyn Provider>>> {
        (**self).spawn_subagent_provider(model_override)
    }

    async fn stream(&self, input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        (**self).stream(input).await
    }
}

/// Type-erased LLM runtime exposed as a chorda service so plugins can run
/// standalone completions (organizers) and bounded tool-using sub-agents
/// (dreamers) without coupling to a concrete [`Provider`] type.
#[async_trait::async_trait]
pub trait LlmRuntime: Send + Sync + 'static {
    async fn complete(
        &self,
        model: Option<&str>,
        input: &[Message],
    ) -> anyhow::Result<Option<Completion>>;

    async fn run_subagent(
        &self,
        model_override: Option<&str>,
        system_prompt: String,
        tools: ToolSink,
        prompt: String,
        max_requests: usize,
    ) -> anyhow::Result<String>;
}

/// Chorda service wrapper around [`LlmRuntime`].
#[derive(Clone)]
pub struct LlmService(pub Arc<dyn LlmRuntime>);

/// Adapts any [`Provider`] into an [`LlmRuntime`].
pub struct ProviderLlmRuntime<P> {
    provider: Arc<P>,
}

impl<P: Provider> ProviderLlmRuntime<P> {
    pub fn new(provider: P) -> Self {
        Self {
            provider: Arc::new(provider),
        }
    }

    pub fn from_arc(provider: Arc<P>) -> Self {
        Self { provider }
    }
}

#[async_trait::async_trait]
impl<P: Provider> LlmRuntime for ProviderLlmRuntime<P> {
    async fn complete(
        &self,
        model: Option<&str>,
        input: &[Message],
    ) -> anyhow::Result<Option<Completion>> {
        self.provider.complete(model, input).await
    }

    async fn run_subagent(
        &self,
        model_override: Option<&str>,
        system_prompt: String,
        tools: ToolSink,
        prompt: String,
        max_requests: usize,
    ) -> anyhow::Result<String> {
        let Some(sub_provider) = self.provider.spawn_subagent_provider(model_override)? else {
            anyhow::bail!("the current provider does not support spawning sub-agents");
        };

        let mut agent = Agent::new(sub_provider);
        agent
            .with_archiving(false)
            .with_max_requests(max_requests)
            .with_system_prompt(system_prompt);
        agent.adopt_tools(&tools);

        let mut events = agent.subscribe_view();
        agent.initialize()?;
        agent
            .continue_turn(prompt, CancellationToken::new())
            .await?;

        let (mut current, mut final_text) = (String::new(), String::new());
        while let Ok(event) = events.try_recv() {
            match event {
                AgentViewEvent::TextDelta(delta) => current.push_str(&delta),
                AgentViewEvent::Completed => final_text = std::mem::take(&mut current),
                _ => {}
            }
        }

        Ok(final_text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(protocol: Protocol, base_url: &str) -> Identity {
        Identity {
            protocol,
            base_url: base_url.to_owned(),
        }
    }

    #[test]
    fn compatible_ignores_a_trailing_slash_on_base_url() {
        assert!(
            identity(Protocol::Anthropic, "https://api.deepseek.com/anthropic/").compatible_with(
                &identity(Protocol::Anthropic, "https://api.deepseek.com/anthropic")
            )
        );
        assert!(
            identity(Protocol::OpenAI, "https://api.openai.com/v1")
                .compatible_with(&identity(Protocol::OpenAI, "https://api.openai.com/v1/"))
        );
    }

    #[test]
    fn incompatible_when_the_protocol_differs() {
        assert!(
            !identity(Protocol::Anthropic, "https://example.com")
                .compatible_with(&identity(Protocol::OpenAI, "https://example.com"))
        );
    }

    #[test]
    fn incompatible_when_the_base_url_differs() {
        assert!(
            !identity(Protocol::Anthropic, "https://api.anthropic.com").compatible_with(&identity(
                Protocol::Anthropic,
                "https://api.deepseek.com/anthropic"
            ))
        );
    }
}

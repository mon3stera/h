use std::{pin::Pin, sync::Arc};

use futures::Stream;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{
    agent::Agent,
    config::ReasoningEffort,
    context::Message,
    event::{AgentViewEvent, ModelSignal},
    tool::{ToolDefinition, ToolSink},
};

pub mod anthropic;
pub mod openai;
mod schema;

pub type ModelEventStream = Pin<Box<dyn Stream<Item = anyhow::Result<ModelSignal>> + Send>>;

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
pub trait Model: Send + Sync + 'static {
    fn name(&self) -> &str;

    fn thinking_effort(&self) -> Option<&str>;

    /// Updates the thinking/reasoning effort for subsequent requests.
    fn set_thinking_effort(&self, _effort: ReasoningEffort) -> anyhow::Result<()> {
        anyhow::bail!("the current provider does not support changing thinking effort")
    }

    /// The upstream this model addresses, when it can say. `None` is for
    /// models that cannot identify themselves (test doubles); resume only
    /// enforces the constraint when both sides report an identity.
    fn identity(&self) -> Option<Identity> {
        None
    }

    fn define_tools(&mut self, specs: Vec<ToolDefinition>) -> anyhow::Result<()>;

    /// Drops dynamically defined tools while keeping any model-built-in server
    /// tools (e.g. web search), used when `/clear` resets deferred tool
    /// expansions for a fresh session.
    fn reset_tools(&mut self) {}

    /// Estimates a normal request, including protocol-specific framing and tools.
    fn estimate_request_tokens(&self, _input: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(None)
    }

    /// Estimates model output without counting request-only tool definitions.
    fn estimate_output_tokens(&self, _output: &[Message]) -> anyhow::Result<Option<usize>> {
        Ok(None)
    }

    /// Replaces the supplied model-facing history with an opaque compacted
    /// window. `None` means this model does not support compaction.
    async fn compact(&self, _input: &[Message]) -> anyhow::Result<Option<Compaction>> {
        Ok(None)
    }

    /// Runs a standalone, tool-free text completion on this model. `None` means
    /// this model does not support standalone completions.
    async fn complete(&self, _input: &[Message]) -> anyhow::Result<Option<Completion>> {
        Ok(None)
    }

    /// Derives a new model instance on the same upstream targeting `model`
    /// with an empty tool list (no built-in server tools), used for auxiliary
    /// tasks such as organizers or sub-agents. `None` means model derivation is
    /// unsupported.
    fn with_model(&self, _model: &str) -> anyhow::Result<Option<Box<dyn Model>>> {
        Ok(None)
    }

    /// Derives an isolated clone of this model with an empty tool list (no
    /// built-in server tools), e.g. for running bounded sub-agents on the same
    /// model. `None` means unsupported.
    fn without_builtin_tools(&self) -> anyhow::Result<Option<Box<dyn Model>>> {
        Ok(None)
    }

    /// Opens one in-flight model request. The returned stream owns that
    /// request, so dropping it must release the connection and stop upstream
    /// work for protocols that support cancellation by disconnect.
    async fn stream(&self, input: &[Message]) -> anyhow::Result<ModelEventStream>;
}

#[async_trait::async_trait]
impl Model for Box<dyn Model> {
    fn name(&self) -> &str {
        (**self).name()
    }

    fn thinking_effort(&self) -> Option<&str> {
        (**self).thinking_effort()
    }

    fn set_thinking_effort(&self, effort: ReasoningEffort) -> anyhow::Result<()> {
        (**self).set_thinking_effort(effort)
    }

    fn identity(&self) -> Option<Identity> {
        (**self).identity()
    }

    fn define_tools(&mut self, specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        (**self).define_tools(specs)
    }

    fn reset_tools(&mut self) {
        (**self).reset_tools()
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

    async fn complete(&self, input: &[Message]) -> anyhow::Result<Option<Completion>> {
        (**self).complete(input).await
    }

    fn with_model(&self, model: &str) -> anyhow::Result<Option<Box<dyn Model>>> {
        (**self).with_model(model)
    }

    fn without_builtin_tools(&self) -> anyhow::Result<Option<Box<dyn Model>>> {
        (**self).without_builtin_tools()
    }

    async fn stream(&self, input: &[Message]) -> anyhow::Result<ModelEventStream> {
        (**self).stream(input).await
    }
}

/// Type-erased LLM runtime exposed as a chorda service so plugins can run
/// standalone completions (organizers) and bounded tool-using sub-agents
/// (dreamers) without coupling to a concrete [`Model`] type.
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

    /// Spawns a standalone [`Model`] instance without built-in server tools for
    /// a subagent or auxiliary worker.
    ///
    /// `model_override` accepts:
    /// - `None` or `Some("inherit")`: clone of the primary model
    /// - `Some("aux")`: the configured auxiliary/compact model (or primary)
    /// - `Some("<name>")`: explicit model name on the same upstream
    fn spawn_model(&self, _model_override: Option<&str>) -> anyhow::Result<Box<dyn Model>> {
        anyhow::bail!("the current LLM runtime does not support spawning standalone models")
    }
}

/// Chorda service wrapper around [`LlmRuntime`].
#[derive(Clone)]
pub struct LlmService(pub Arc<dyn LlmRuntime>);

/// Adapts any [`Model`] into an [`LlmRuntime`], optionally routing auxiliary
/// completions and sub-agents to a configured default auxiliary model (such as
/// `compact_model`).
pub struct ModelLlmRuntime<M> {
    model: Arc<M>,
    default_aux_model: Option<String>,
}

impl<M: Model> ModelLlmRuntime<M> {
    pub fn new(model: M) -> Self {
        Self {
            model: Arc::new(model),
            default_aux_model: None,
        }
    }

    pub fn from_arc(model: Arc<M>) -> Self {
        Self {
            model,
            default_aux_model: None,
        }
    }

    /// Sets the default model name used for auxiliary completions and
    /// sub-agents when callers do not pass an explicit override.
    pub fn with_aux_model(mut self, model: Option<String>) -> Self {
        self.default_aux_model = model;
        self
    }
}

#[async_trait::async_trait]
impl<M: Model> LlmRuntime for ModelLlmRuntime<M> {
    async fn complete(
        &self,
        model: Option<&str>,
        input: &[Message],
    ) -> anyhow::Result<Option<Completion>> {
        let target = model.or(self.default_aux_model.as_deref());
        if let Some(name) = target
            && name != self.model.name()
            && let Some(derived) = self.model.with_model(name)?
        {
            return derived.complete(input).await;
        }
        self.model.complete(input).await
    }

    async fn run_subagent(
        &self,
        model_override: Option<&str>,
        system_prompt: String,
        tools: ToolSink,
        prompt: String,
        max_requests: usize,
    ) -> anyhow::Result<String> {
        let target = model_override.or(self.default_aux_model.as_deref());
        let sub_model = if let Some(name) = target.filter(|&name| name != self.model.name()) {
            self.model.with_model(name)?
        } else {
            self.model.without_builtin_tools()?
        };
        let Some(sub_model) = sub_model else {
            anyhow::bail!("the current model does not support spawning sub-agents");
        };

        let mut agent = Agent::new(sub_model);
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

    fn spawn_model(&self, model_override: Option<&str>) -> anyhow::Result<Box<dyn Model>> {
        let resolved = match model_override.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("inherit") => None,
            Some("aux") => self.default_aux_model.as_deref(),
            Some(explicit) => Some(explicit),
        };

        let model = if let Some(name) = resolved.filter(|&name| name != self.model.name()) {
            self.model.with_model(name)?
        } else {
            self.model.without_builtin_tools()?
        };

        model.ok_or_else(|| {
            anyhow::anyhow!("the current model does not support spawning standalone subagent models")
        })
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

    #[tokio::test]
    async fn llm_runtime_routes_complete_and_subagent_via_model_derivation() {
        use futures::{StreamExt, stream};

        use crate::event::CompletedReason;

        struct StubModel {
            model_name: String,
            builtin_tools: bool,
        }

        #[async_trait::async_trait]
        impl Model for StubModel {
            fn name(&self) -> &str {
                &self.model_name
            }

            fn thinking_effort(&self) -> Option<&str> {
                None
            }

            fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
                Ok(())
            }

            async fn complete(&self, _input: &[Message]) -> anyhow::Result<Option<Completion>> {
                Ok(Some(Completion {
                    text: format!(
                        "complete:{}:builtin={}",
                        self.model_name, self.builtin_tools
                    ),
                    total_tokens: Some(10),
                }))
            }

            fn with_model(&self, model: &str) -> anyhow::Result<Option<Box<dyn Model>>> {
                Ok(Some(Box::new(Self {
                    model_name: model.to_owned(),
                    builtin_tools: false,
                })))
            }

            fn without_builtin_tools(&self) -> anyhow::Result<Option<Box<dyn Model>>> {
                Ok(Some(Box::new(Self {
                    model_name: self.model_name.clone(),
                    builtin_tools: false,
                })))
            }

            async fn stream(&self, _input: &[Message]) -> anyhow::Result<ModelEventStream> {
                let text = format!("stream:{}:builtin={}", self.model_name, self.builtin_tools);
                Ok(stream::iter(vec![
                    Ok(ModelSignal::TextDelta(text)),
                    Ok(ModelSignal::Completed {
                        reason: CompletedReason::Final,
                        usage: None,
                    }),
                ])
                .boxed())
            }
        }

        let runtime = ModelLlmRuntime::new(StubModel {
            model_name: "primary".to_owned(),
            builtin_tools: true,
        })
        .with_aux_model(Some("aux-fast".to_owned()));

        // Default complete routes to aux_model via with_model.
        let aux = runtime
            .complete(None, &[Message::User("hi".into())])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(aux.text, "complete:aux-fast:builtin=false");

        // Explicit override equal to primary runs on primary directly.
        let direct = runtime
            .complete(Some("primary"), &[Message::User("hi".into())])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(direct.text, "complete:primary:builtin=true");

        // Subagent with same model strips builtin tools via without_builtin_tools.
        let sub_primary = runtime
            .run_subagent(
                Some("primary"),
                "sys".to_owned(),
                ToolSink::new(),
                "go".to_owned(),
                2,
            )
            .await
            .unwrap();
        assert_eq!(sub_primary, "stream:primary:builtin=false");

        // Subagent with default aux model derives aux-fast without builtin tools.
        let sub_aux = runtime
            .run_subagent(None, "sys".to_owned(), ToolSink::new(), "go".to_owned(), 2)
            .await
            .unwrap();
        assert_eq!(sub_aux, "stream:aux-fast:builtin=false");
    }
}

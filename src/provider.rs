use h_core::{
    context::Message,
    provider::{
        Compaction, Completion, Identity, Provider, ProviderEventStream,
        anthropic::AnthropicProvider, openai::OpenAIProvider,
    },
    tool::ToolDefinition,
};

pub enum Client {
    OpenAI(OpenAIProvider),
    Anthropic(AnthropicProvider),
}

#[async_trait::async_trait]
impl Provider for Client {
    fn model(&self) -> &str {
        match self {
            Self::OpenAI(provider) => provider.model(),
            Self::Anthropic(provider) => provider.model(),
        }
    }

    fn identity(&self) -> Option<Identity> {
        match self {
            Self::OpenAI(provider) => provider.identity(),
            Self::Anthropic(provider) => provider.identity(),
        }
    }

    fn thinking_effort(&self) -> Option<&str> {
        match self {
            Self::OpenAI(provider) => provider.thinking_effort(),
            Self::Anthropic(provider) => provider.thinking_effort(),
        }
    }

    fn define_tools(&mut self, specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        match self {
            Self::OpenAI(provider) => provider.define_tools(specs),
            Self::Anthropic(provider) => provider.define_tools(specs),
        }
    }

    fn estimate_request_tokens(&self, input: &[Message]) -> anyhow::Result<Option<usize>> {
        match self {
            Self::OpenAI(provider) => provider.estimate_request_tokens(input),
            Self::Anthropic(provider) => provider.estimate_request_tokens(input),
        }
    }

    fn estimate_output_tokens(&self, output: &[Message]) -> anyhow::Result<Option<usize>> {
        match self {
            Self::OpenAI(provider) => provider.estimate_output_tokens(output),
            Self::Anthropic(provider) => provider.estimate_output_tokens(output),
        }
    }

    async fn compact(&self, input: &[Message]) -> anyhow::Result<Option<Compaction>> {
        match self {
            Self::OpenAI(provider) => provider.compact(input).await,
            Self::Anthropic(provider) => provider.compact(input).await,
        }
    }

    async fn complete(
        &self,
        model: Option<&str>,
        input: &[Message],
    ) -> anyhow::Result<Option<Completion>> {
        match self {
            Self::OpenAI(provider) => provider.complete(model, input).await,
            Self::Anthropic(provider) => provider.complete(model, input).await,
        }
    }

    fn spawn_subagent_provider(
        &self,
        model_override: Option<&str>,
    ) -> anyhow::Result<Option<Box<dyn Provider>>> {
        match self {
            Self::OpenAI(provider) => provider.spawn_subagent_provider(model_override),
            Self::Anthropic(provider) => provider.spawn_subagent_provider(model_override),
        }
    }

    async fn stream(&self, input: &[Message]) -> anyhow::Result<ProviderEventStream> {
        match self {
            Self::OpenAI(provider) => provider.stream(input).await,
            Self::Anthropic(provider) => provider.stream(input).await,
        }
    }
}

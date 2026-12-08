use h_core::{
    config::ReasoningEffort,
    context::Message,
    model::{
        Compaction, Completion, Identity, Model, ModelEventStream, anthropic::AnthropicModel,
        openai::OpenAIModel,
    },
    tool::ToolDefinition,
};

pub enum Client {
    OpenAI(OpenAIModel),
    Anthropic(AnthropicModel),
}

#[async_trait::async_trait]
impl Model for Client {
    fn name(&self) -> &str {
        match self {
            Self::OpenAI(model) => model.name(),
            Self::Anthropic(model) => model.name(),
        }
    }

    fn identity(&self) -> Option<Identity> {
        match self {
            Self::OpenAI(model) => model.identity(),
            Self::Anthropic(model) => model.identity(),
        }
    }

    fn thinking_effort(&self) -> Option<&str> {
        match self {
            Self::OpenAI(model) => model.thinking_effort(),
            Self::Anthropic(model) => model.thinking_effort(),
        }
    }

    fn set_thinking_effort(&self, effort: ReasoningEffort) -> anyhow::Result<()> {
        match self {
            Self::OpenAI(model) => model.set_thinking_effort(effort),
            Self::Anthropic(model) => model.set_thinking_effort(effort),
        }
    }

    fn define_tools(&mut self, specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        match self {
            Self::OpenAI(model) => model.define_tools(specs),
            Self::Anthropic(model) => model.define_tools(specs),
        }
    }

    fn reset_tools(&mut self) {
        match self {
            Self::OpenAI(model) => model.reset_tools(),
            Self::Anthropic(model) => model.reset_tools(),
        }
    }

    fn estimate_request_tokens(&self, input: &[Message]) -> anyhow::Result<Option<usize>> {
        match self {
            Self::OpenAI(model) => model.estimate_request_tokens(input),
            Self::Anthropic(model) => model.estimate_request_tokens(input),
        }
    }

    fn estimate_output_tokens(&self, output: &[Message]) -> anyhow::Result<Option<usize>> {
        match self {
            Self::OpenAI(model) => model.estimate_output_tokens(output),
            Self::Anthropic(model) => model.estimate_output_tokens(output),
        }
    }

    async fn compact(&self, input: &[Message]) -> anyhow::Result<Option<Compaction>> {
        match self {
            Self::OpenAI(model) => model.compact(input).await,
            Self::Anthropic(model) => model.compact(input).await,
        }
    }

    async fn complete(&self, input: &[Message]) -> anyhow::Result<Option<Completion>> {
        match self {
            Self::OpenAI(model) => model.complete(input).await,
            Self::Anthropic(model) => model.complete(input).await,
        }
    }

    fn with_model(&self, model_name: &str) -> anyhow::Result<Option<Box<dyn Model>>> {
        match self {
            Self::OpenAI(model) => model.with_model(model_name),
            Self::Anthropic(model) => model.with_model(model_name),
        }
    }

    fn without_builtin_tools(&self) -> anyhow::Result<Option<Box<dyn Model>>> {
        match self {
            Self::OpenAI(model) => model.without_builtin_tools(),
            Self::Anthropic(model) => model.without_builtin_tools(),
        }
    }

    async fn stream(&self, input: &[Message]) -> anyhow::Result<ModelEventStream> {
        match self {
            Self::OpenAI(model) => model.stream(input).await,
            Self::Anthropic(model) => model.stream(input).await,
        }
    }
}

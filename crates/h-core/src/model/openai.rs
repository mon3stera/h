use async_openai::{
    Client,
    config::OpenAIConfig,
    error::OpenAIError,
    types::responses::{
        Reasoning, ReasoningEffort as OpenAIReasoningEffort, ResponseStreamEvent,
        Tool as OpenAITool, WebSearchTool,
    },
};
use futures::StreamExt;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use tiktoken_rs::{bpe_for_model, o200k_base_singleton};

use crate::{
    config::ReasoningEffort,
    context::Message,
    event::ModelSignal,
    model::{Compaction, Completion, Identity, Model, ModelEventStream, Protocol},
    tool::ToolDefinition,
};

mod compact;
mod config;
mod convert;
#[cfg(test)]
mod tests;
mod tool_schema;

use compact::{CompactMode, CompactRequest, CompactResponse, is_unsupported_compact_error};
use config::reasoning_effort_name;
pub use config::{OpenAIModelConfig, supports_prompt_cache_key};
use convert::{cache_write_tokens, patch};

fn is_ignorable_stream_event(error: &OpenAIError) -> bool {
    let OpenAIError::JSONDeserialize(_, raw) = error else {
        return false;
    };

    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| value.get("type").and_then(Value::as_str).map(str::to_owned))
        .is_some_and(|event_type| event_type == "response.metadata")
}

pub struct OpenAIModel {
    config: OpenAIModelConfig,
    reasoning_effort: Mutex<OpenAIReasoningEffort>,
    client: Client<OpenAIConfig>,
    tools: Vec<OpenAITool>,
    builtin_tool_count: usize,
    compact_mode: Mutex<CompactMode>,
}

#[derive(Serialize)]
struct ResponseRequest {
    model: String,
    input: Vec<Value>,
    tools: Vec<OpenAITool>,
    stream: bool,
    reasoning: Reasoning,
    include: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
}

impl OpenAIModel {
    pub fn from_config(config: OpenAIModelConfig) -> Self {
        Self::build(
            config,
            vec![async_openai::types::responses::Tool::WebSearch(
                WebSearchTool::default(),
            )],
        )
    }

    pub(crate) fn from_config_without_builtin_tools(config: OpenAIModelConfig) -> Self {
        Self::build(config, Vec::new())
    }

    fn build(config: OpenAIModelConfig, tools: Vec<OpenAITool>) -> Self {
        let client_config = OpenAIConfig::new()
            .with_api_base(&config.base_url)
            .with_api_key(&config.bearer_token);

        let client = Client::with_config(client_config);
        let reasoning_effort = Mutex::new(config.reasoning_effort.clone());

        let builtin_tool_count = tools.len();

        Self {
            config,
            reasoning_effort,
            client,
            tools,
            builtin_tool_count,
            compact_mode: Mutex::new(CompactMode::Native),
        }
    }

    fn build_request(&self, input: Vec<Value>) -> anyhow::Result<ResponseRequest> {
        Ok(ResponseRequest {
            model: self.config.model.clone(),
            input,
            tools: self.tools.clone(),
            stream: true,
            reasoning: Reasoning::from(self.reasoning_effort.lock().clone()),
            include: vec![
                "reasoning.encrypted_content",
                "web_search_call.action.sources",
            ],
            prompt_cache_key: self.config.prompt_cache_key.clone(),
        })
    }
}

#[async_trait::async_trait]
impl Model for OpenAIModel {
    fn name(&self) -> &str {
        &self.config.model
    }

    fn identity(&self) -> Option<Identity> {
        Some(Identity {
            protocol: Protocol::OpenAI,
            base_url: self.config.base_url.clone(),
        })
    }

    fn thinking_effort(&self) -> Option<&str> {
        Some(reasoning_effort_name(&self.reasoning_effort.lock()))
    }

    fn set_thinking_effort(&self, effort: ReasoningEffort) -> anyhow::Result<()> {
        *self.reasoning_effort.lock() = effort.into();
        Ok(())
    }

    fn define_tools(&mut self, specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
        let tool_count = specs.len();
        self.tools.extend(
            specs
                .into_iter()
                .map(Self::compile_tool)
                .collect::<anyhow::Result<Vec<_>>>()?,
        );
        tracing::info!(
            event = "provider.tools.defined",
            provider = "openai",
            tool_count
        );
        Ok(())
    }

    fn reset_tools(&mut self) {
        self.tools.truncate(self.builtin_tool_count);
    }

    fn estimate_request_tokens(&self, input: &[Message]) -> anyhow::Result<Option<usize>> {
        let (input_tokens, tools) = (
            self.estimate_messages(input)?,
            serde_json::to_string(&self.tools)?,
        );
        let tokenizer =
            bpe_for_model(&self.config.model).unwrap_or_else(|_| o200k_base_singleton());

        Ok(Some(
            input_tokens.saturating_add(tokenizer.count_ordinary(&tools)),
        ))
    }

    fn estimate_output_tokens(&self, output: &[Message]) -> anyhow::Result<Option<usize>> {
        self.estimate_messages(output).map(Some)
    }

    async fn compact(&self, messages: &[Message]) -> anyhow::Result<Option<Compaction>> {
        let input = Self::input(messages)?;
        if input.is_empty() {
            return Ok(None);
        }

        if *self.compact_mode.lock() == CompactMode::Model {
            return self.compact_with_model(input).await.map(Some);
        }

        let request = CompactRequest {
            model: self.config.compact_model().to_owned(),
            input: input.clone(),
        };
        let input_tokens = self.estimate_values_with(self.config.compact_model(), &input)?;
        let response: CompactResponse = match self.client.responses().compact_byot(request).await {
            Ok(response) => response,
            Err(error) if is_unsupported_compact_error(&error) => {
                *self.compact_mode.lock() = CompactMode::Model;

                tracing::warn!(
                    event = "provider.context.compact_fallback",
                    provider = "openai",
                    reason = "native_unsupported",
                    error = error.to_string(),
                );

                return self.compact_with_model(input).await.map(Some);
            }
            Err(error) => return Err(error.into()),
        };
        let item_count = response.output.len();
        let output_tokens =
            self.estimate_values_with(self.config.compact_model(), &response.output)?;
        let state = serde_json::to_vec(&response.output)?;
        let total_tokens = input_tokens.saturating_add(output_tokens);

        tracing::info!(
            event = "provider.context.compacted",
            provider = "openai",
            method = "native",
            model = self.config.compact_model(),
            item_count,
            state_bytes = state.len(),
            estimated_input_tokens = input_tokens,
            estimated_output_tokens = output_tokens,
            estimated_total_tokens = total_tokens,
        );

        Ok(Some(Compaction::new(state, Some(total_tokens))))
    }

    async fn complete(&self, messages: &[Message]) -> anyhow::Result<Option<Completion>> {
        let input = Self::input(messages)?;
        if input.is_empty() {
            return Ok(None);
        }
        self.complete_with_model(&self.config.model, input)
            .await
            .map(Some)
    }

    fn with_model(&self, model: &str) -> anyhow::Result<Option<Box<dyn Model>>> {
        let mut config = self.config.clone();
        config.reasoning_effort = self.reasoning_effort.lock().clone();
        if !supports_prompt_cache_key(model) {
            config.prompt_cache_key = None;
        }
        config.model = model.to_owned();

        Ok(Some(Box::new(Self::from_config_without_builtin_tools(
            config,
        ))))
    }

    fn without_builtin_tools(&self) -> anyhow::Result<Option<Box<dyn Model>>> {
        let mut config = self.config.clone();
        config.reasoning_effort = self.reasoning_effort.lock().clone();
        Ok(Some(Box::new(Self::from_config_without_builtin_tools(
            config,
        ))))
    }

    async fn stream(&self, messages: &[Message]) -> anyhow::Result<ModelEventStream> {
        let message_count = messages.len();
        let tool_count = self.tools.len();
        let input = Self::input(messages)?;

        let request = self.build_request(input)?;

        // Keep this as a foreground Responses request. OpenAI's explicit
        // `/cancel` endpoint is background-only; synchronous cancellation is
        // performed by dropping this stream, which closes the SSE connection.
        let stream = self
            .client
            .responses()
            .create_stream_byot::<_, Value>(request)
            .await?
            .map(|event| match event {
                Ok(mut value) => {
                    patch(&mut value);
                    let cache_write_tokens = cache_write_tokens(&value);
                    let raw = serde_json::to_string(&value).unwrap();
                    serde_json::from_value::<ResponseStreamEvent>(value)
                        .map(|event| (event, cache_write_tokens))
                        .map_err(|error| OpenAIError::JSONDeserialize(error, raw))
                }
                Err(error) => Err(error),
            })
            .filter_map(|result| async move {
                match result {
                    Ok((event, cache_write_tokens)) => {
                        let mut signal = match Self::signal(event) {
                            Ok(signal) => signal,
                            Err(error) => return Some(Err(error)),
                        };
                        if let ModelSignal::Completed {
                            usage: Some(usage), ..
                        } = &mut signal
                        {
                            usage.cache_write_tokens = cache_write_tokens;
                        }
                        Some(Ok(signal))
                    }
                    Err(err) if is_ignorable_stream_event(&err) => None,
                    Err(error) => Some(Err(anyhow::Error::from(error))),
                }
            })
            .boxed();

        tracing::info!(
            event = "provider.stream.opened",
            provider = "openai",
            message_count,
            tool_count
        );

        Ok(stream)
    }
}

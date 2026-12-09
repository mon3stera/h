use anthropic_rust_sdk::{
    Anthropic, ClientOptions, ContentBlockParam, MessageContent, MessageCreateParams,
    MessageCreateResult, MessageParam, Role,
};
use futures::{StreamExt, stream};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiktoken_rs::{bpe_for_model, o200k_base_singleton};

use crate::{
    config::ReasoningEffort,
    context::Message,
    model::{Compaction, Completion, Identity, Model, ModelEventStream, Protocol},
    tool::ToolDefinition,
};

mod config;
mod conversation;
mod parser;
#[cfg(test)]
mod tests;

pub use config::AnthropicModelConfig;
use config::{effort_name, thinking};
use conversation::{conversation, redact_images};
use parser::EventParser;

const MAX_OUTPUT_TOKENS: u64 = 32_768;
const MAX_COMPACT_OUTPUT_TOKENS: u64 = 8_192;
const UNKNOWN_IMAGE_TOKENS: usize = 1024;
const COMPACT_PROMPT: &str = "Create a concise continuation state from the conversation. \
Preserve the current user request verbatim, decisions, constraints, exact file paths, code changes, \
relevant tool results, failures, and pending work. Clearly distinguish completed work from the next \
action the assistant must take. Never describe context compression itself as the user's task. Never \
invent tools, results, files, or decisions that are absent from the input. Do not continue the task \
or call tools. Output only the continuation state without wrapper tags.";
const SUMMARY_OPEN: &str = "<context_summary>";
const SUMMARY_CLOSE: &str = "</context_summary>";
const SUMMARY_CONTINUE: &str = "Continue the pending task using the context above.";

pub struct AnthropicModel {
    config: AnthropicModelConfig,
    reasoning_effort: Mutex<ReasoningEffort>,
    client: Anthropic,
    tools: Vec<Value>,
    builtin_tool_count: usize,
}

#[derive(Deserialize, Serialize)]
struct StoredCompaction {
    protocol: String,
    messages: Vec<MessageParam>,
}

impl AnthropicModel {
    pub fn from_config(config: AnthropicModelConfig) -> anyhow::Result<Self> {
        Self::build(
            config,
            vec![json!({
                "type": "web_search_20250305",
                "name": "web_search",
            })],
        )
    }

    pub(crate) fn from_config_without_builtin_tools(
        config: AnthropicModelConfig,
    ) -> anyhow::Result<Self> {
        Self::build(config, Vec::new())
    }

    fn build(config: AnthropicModelConfig, tools: Vec<Value>) -> anyhow::Result<Self> {
        let client = Anthropic::with_options(ClientOptions {
            api_key: config.api_key.clone(),
            auth_token: config.auth_token.clone(),
            base_url: Some(config.base_url.clone()),
            max_retries: Some(0),
            ..Default::default()
        })?;
        let reasoning_effort = Mutex::new(config.reasoning_effort);

        let builtin_tool_count = tools.len();

        Ok(Self {
            config,
            reasoning_effort,
            client,
            tools,
            builtin_tool_count,
        })
    }

    fn request(&self, input: &[Message]) -> anyhow::Result<MessageCreateParams> {
        let (system, messages) = conversation(input)?;
        let mut request =
            MessageCreateParams::new(self.config.model.clone(), MAX_OUTPUT_TOKENS, messages)
                .stream(true);

        request.system = (!system.is_empty()).then_some(MessageContent::Blocks(system));
        request.tools = (!self.tools.is_empty()).then_some(self.tools.clone());
        request.tool_choice = (!self.tools.is_empty()).then(|| json!({ "type": "auto" }));
        request.thinking = Some(thinking(*self.reasoning_effort.lock()));

        Ok(request)
    }

    fn estimate(&self, input: &[Message], include_tools: bool) -> anyhow::Result<usize> {
        let mut request = serde_json::to_value(self.request(input)?)?;

        if !include_tools && let Some(object) = request.as_object_mut() {
            object.remove("tools");
            object.remove("tool_choice");
        }

        self.estimate_value_with(&self.config.model, request, input)
    }

    /// Estimates a request as the named model would tokenize it.
    fn estimate_value_with(
        &self,
        model: &str,
        mut value: Value,
        input: &[Message],
    ) -> anyhow::Result<usize> {
        let image_count = redact_images(&mut value);

        let serialized = serde_json::to_string(&value)?;
        let tokenizer = bpe_for_model(model).unwrap_or_else(|_| o200k_base_singleton());
        let text_tokens = tokenizer.count_ordinary(&serialized);
        let image_tokens = input
            .iter()
            .flat_map(|message| match message {
                Message::User(input) => input.images().collect::<Vec<_>>(),
                Message::ToolCallResult { images, .. } => images.iter().collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .map(|image| image.estimated_tokens())
            .sum::<usize>();

        Ok(text_tokens
            .saturating_sub(image_count.saturating_mul(UNKNOWN_IMAGE_TOKENS))
            .saturating_add(image_tokens))
    }

    fn compact_request(&self, input: &[Message]) -> anyhow::Result<MessageCreateParams> {
        let (_, messages) = conversation(input)?;
        let mut request = MessageCreateParams::new(
            self.config.compact_model(),
            MAX_COMPACT_OUTPUT_TOKENS,
            messages,
        );

        request.system = Some(MessageContent::Blocks(vec![ContentBlockParam::text(
            COMPACT_PROMPT,
        )]));
        request.thinking = Some(json!({ "type": "disabled" }));

        Ok(request)
    }

    fn compaction(text: &str) -> anyhow::Result<Vec<u8>> {
        if text.trim().is_empty() {
            anyhow::bail!("the compaction model returned no text");
        }

        let summary = format!(
            "{SUMMARY_OPEN}\n{}\n{SUMMARY_CLOSE}\n\n{SUMMARY_CONTINUE}",
            text.trim()
        );
        let state = StoredCompaction {
            protocol: "anthropic".to_owned(),
            messages: vec![MessageParam {
                role: Role::User,
                content: MessageContent::Blocks(vec![ContentBlockParam::text(summary)]),
            }],
        };

        Ok(serde_json::to_vec(&state)?)
    }

    fn compile_tool(spec: ToolDefinition) -> anyhow::Result<Value> {
        let input_schema = super::schema::sanitize(&spec.arguments)?;

        Ok(json!({
            "name": spec.name,
            "description": spec.description,
            "input_schema": input_schema,
        }))
    }
}

#[async_trait::async_trait]
impl Model for AnthropicModel {
    fn name(&self) -> &str {
        &self.config.model
    }

    fn identity(&self) -> Option<Identity> {
        Some(Identity {
            protocol: Protocol::Anthropic,
            base_url: self.config.base_url.clone(),
        })
    }

    fn thinking_effort(&self) -> Option<&str> {
        Some(effort_name(*self.reasoning_effort.lock()))
    }

    fn set_thinking_effort(&self, effort: ReasoningEffort) -> anyhow::Result<()> {
        *self.reasoning_effort.lock() = effort;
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
            provider = "anthropic",
            tool_count
        );

        Ok(())
    }

    fn reset_tools(&mut self) {
        self.tools.truncate(self.builtin_tool_count);
    }

    fn estimate_request_tokens(&self, input: &[Message]) -> anyhow::Result<Option<usize>> {
        self.estimate(input, true).map(Some)
    }

    fn estimate_output_tokens(&self, output: &[Message]) -> anyhow::Result<Option<usize>> {
        self.estimate(output, false).map(Some)
    }

    async fn compact(&self, input: &[Message]) -> anyhow::Result<Option<Compaction>> {
        if input.is_empty() {
            return Ok(None);
        }

        let request = self.compact_request(input)?;
        let input_tokens = self.estimate_value_with(
            self.config.compact_model(),
            serde_json::to_value(&request)?,
            input,
        )?;
        let response = match self.client.messages().create(request).await? {
            MessageCreateResult::Message(message) => message,
            MessageCreateResult::Stream(_) => {
                anyhow::bail!("Anthropic returned a streaming compaction response")
            }
        };
        let text = response
            .content
            .iter()
            .filter_map(|block| block.text())
            .collect::<Vec<_>>()
            .join("\n");
        let tokenizer =
            bpe_for_model(self.config.compact_model()).unwrap_or_else(|_| o200k_base_singleton());
        let output_tokens = tokenizer.count_ordinary(&text);
        let state = Self::compaction(&text)?;
        let total_tokens = input_tokens.saturating_add(output_tokens);

        tracing::info!(
            event = "provider.context.compacted",
            provider = "anthropic",
            method = "model",
            model = self.config.compact_model(),
            state_bytes = state.len(),
            estimated_input_tokens = input_tokens,
            estimated_output_tokens = output_tokens,
            estimated_total_tokens = total_tokens,
        );

        Ok(Some(Compaction::new(state, Some(total_tokens))))
    }

    async fn complete(&self, input: &[Message]) -> anyhow::Result<Option<Completion>> {
        if input.is_empty() {
            return Ok(None);
        }

        let target_model = self.config.model.as_str();
        let (system, messages) = conversation(input)?;
        let mut request =
            MessageCreateParams::new(target_model, MAX_COMPACT_OUTPUT_TOKENS, messages);
        request.system = (!system.is_empty()).then_some(MessageContent::Blocks(system));
        request.thinking = Some(json!({ "type": "disabled" }));

        let input_tokens =
            self.estimate_value_with(target_model, serde_json::to_value(&request)?, input)?;
        let response = match self.client.messages().create(request).await? {
            MessageCreateResult::Message(message) => message,
            MessageCreateResult::Stream(_) => {
                anyhow::bail!("Anthropic returned a streaming completion response")
            }
        };
        let text = response
            .content
            .iter()
            .filter_map(|block| block.text())
            .collect::<Vec<_>>()
            .join("\n");

        if text.trim().is_empty() {
            anyhow::bail!("the completion model returned no text");
        }

        let tokenizer = bpe_for_model(target_model).unwrap_or_else(|_| o200k_base_singleton());
        let output_tokens = tokenizer.count_ordinary(&text);
        let total_tokens = input_tokens.saturating_add(output_tokens);

        Ok(Some(Completion {
            text,
            total_tokens: Some(total_tokens),
        }))
    }

    fn with_model(&self, model: &str) -> anyhow::Result<Option<Box<dyn Model>>> {
        let mut config = self.config.clone();
        config.reasoning_effort = *self.reasoning_effort.lock();
        config.model = model.to_owned();
        Ok(Some(Box::new(Self::from_config_without_builtin_tools(
            config,
        )?)))
    }

    fn without_builtin_tools(&self) -> anyhow::Result<Option<Box<dyn Model>>> {
        let mut config = self.config.clone();
        config.reasoning_effort = *self.reasoning_effort.lock();
        Ok(Some(Box::new(Self::from_config_without_builtin_tools(
            config,
        )?)))
    }

    async fn stream(&self, input: &[Message]) -> anyhow::Result<ModelEventStream> {
        let (message_count, tool_count) = (input.len(), self.tools.len());
        let request = self.request(input)?;
        let events = match self.client.messages().create(request).await? {
            MessageCreateResult::Stream(events) => events,
            MessageCreateResult::Message(_) => {
                anyhow::bail!("Anthropic returned a non-streaming response")
            }
        };
        let mut parser = EventParser::default();
        let stream = events
            .map(move |event| match event {
                Ok(event) => parser.push(event),
                Err(error) => Err(error.into()),
            })
            .flat_map(|result| {
                let signals = match result {
                    Ok(signals) => signals.into_iter().map(Ok).collect(),
                    Err(error) => vec![Err(error)],
                };

                stream::iter(signals)
            })
            .boxed();

        tracing::info!(
            event = "provider.stream.opened",
            provider = "anthropic",
            message_count,
            tool_count
        );

        Ok(stream)
    }
}

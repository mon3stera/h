//! Conversion between conversation messages and Responses API items, stream
//! event mapping, and local token estimation.

use async_openai::types::responses::{
    EasyInputContent, EasyInputMessage, FunctionCallOutput, FunctionCallOutputItemParam,
    FunctionToolCall, FunctionToolCallOutputResource, ImageDetail, InputContent, InputImageContent,
    InputItem, InputTextContent, Item, MessageType, OutputItem, OutputMessageContent, OutputStatus,
    ResponseStreamEvent, Role, WebSearchToolCall, WebSearchToolCallAction, WebSearchToolCallStatus,
};
use serde_json::{Value, json};
use tiktoken_rs::{bpe_for_model, o200k_base_singleton};

use super::OpenAIModel;
use crate::{
    context::{Message, Search, SearchAction, SearchSource, SearchStatus},
    event::{CompletedReason, ModelSignal, Usage},
    input::{InputPart, UserInput},
    tool::{ToolCall, ToolCallResult},
};

/// Used only when provider-native compacted items no longer carry dimensions.
const UNKNOWN_IMAGE_TOKENS: usize = 1024;

fn redact_images(value: &mut Value) -> usize {
    match value {
        Value::Array(values) => values.iter_mut().map(redact_images).sum(),
        Value::Object(object) => {
            let is_image = object.get("type").and_then(Value::as_str) == Some("input_image");

            if is_image && let Some(url) = object.get_mut("image_url") {
                *url = Value::String("[image data]".to_owned());
            }

            usize::from(is_image) + object.values_mut().map(redact_images).sum::<usize>()
        }
        _ => 0,
    }
}

impl OpenAIModel {
    pub(super) fn signal(event: ResponseStreamEvent) -> anyhow::Result<ModelSignal> {
        match event {
            ResponseStreamEvent::ResponseOutputItemDone(done) => match done.item {
                OutputItem::FunctionCall(call) => {
                    tracing::info!(
                        event = "provider.tool_call.requested",
                        provider = "openai",
                        tool_name = call.name
                    );
                    let arguments = serde_json::from_str(&call.arguments)?;

                    Ok(ModelSignal::ToolCallStarted(ToolCall::new(
                        call.call_id,
                        call.name,
                        arguments,
                    )))
                }
                OutputItem::FunctionCallOutput(call) => {
                    let output = match call.output {
                        FunctionCallOutput::Text(text) => {
                            serde_json::from_str(&text).unwrap_or(Value::String(text))
                        }
                        FunctionCallOutput::Content(content) => serde_json::to_value(content)?,
                    };

                    Ok(ModelSignal::ToolCallCompleted(ToolCallResult::success(
                        call.call_id,
                        output,
                    )))
                }
                item @ OutputItem::Reasoning(_) => {
                    Ok(ModelSignal::Reasoning(serde_json::to_vec(&item)?))
                }
                OutputItem::WebSearchCall(call) => Ok(ModelSignal::Search(search(call)?)),
                _ => Ok(ModelSignal::Unsupported),
            },
            ResponseStreamEvent::ResponseOutputTextDelta(delta) => {
                Ok(ModelSignal::TextDelta(delta.delta))
            }
            ResponseStreamEvent::ResponseCompleted(completed) => {
                let need_call = completed
                    .response
                    .output
                    .iter()
                    .any(|item| matches!(item, OutputItem::FunctionCall(_)));
                let usage = completed.response.usage.as_ref().map(|usage| Usage {
                    input_tokens: usage.input_tokens as usize,
                    output_tokens: usage.output_tokens as usize,
                    cached_tokens: Some(usage.input_tokens_details.cached_tokens as usize),
                    // `cache_write_tokens` is not modelled by the SDK type and
                    // is recovered from the raw event in `stream` instead.
                    cache_write_tokens: None,
                });
                tracing::info!(
                    event = "provider.response.completed",
                    provider = "openai",
                    completion_reason = if need_call {
                        "needs_tool_call"
                    } else {
                        "final"
                    },
                    input_tokens = usage.map(|usage| usage.input_tokens),
                    output_tokens = usage.map(|usage| usage.output_tokens),
                );

                Ok(ModelSignal::Completed {
                    reason: if need_call {
                        CompletedReason::NeedCall
                    } else {
                        CompletedReason::Final
                    },
                    usage,
                })
            }
            ResponseStreamEvent::ResponseFailed(failed) => {
                let message = failed
                    .response
                    .error
                    .as_ref()
                    .map(|error| error.message.as_str())
                    .unwrap_or("provider response failed");

                anyhow::bail!(message.to_owned())
            }
            ResponseStreamEvent::ResponseIncomplete(incomplete) => {
                let reason = incomplete
                    .response
                    .incomplete_details
                    .as_ref()
                    .map(|details| details.reason.as_str())
                    .unwrap_or("unknown reason");

                anyhow::bail!("provider response incomplete: {reason}")
            }
            ResponseStreamEvent::ResponseError(error) => {
                anyhow::bail!("provider stream error: {}", error.message)
            }
            _ => Ok(ModelSignal::Unsupported),
        }
    }

    pub(super) fn input(messages: &[Message]) -> anyhow::Result<Vec<Value>> {
        let mut input = Vec::with_capacity(messages.len());

        for message in messages {
            match message {
                Message::Compaction(compaction) => {
                    let items = serde_json::from_slice::<Vec<Value>>(compaction.state())?;
                    input.extend(items);
                }
                Message::Reasoning(item) => input.push(serde_json::from_slice(item)?),
                Message::Search(search) => input.push(serde_json::from_slice(search.state())?),
                message => input.push(serde_json::to_value(Self::input_item(message.clone()))?),
            }
        }

        Ok(input)
    }

    pub(super) fn input_item(message: Message) -> InputItem {
        match message {
            Message::User(input) => Self::user_input_item(input),
            Message::System(text) => EasyInputMessage {
                r#type: MessageType::Message,
                role: Role::System,
                content: EasyInputContent::Text(text),
                phase: None,
            }
            .into(),
            Message::Assistant(text) => EasyInputMessage {
                r#type: MessageType::Message,
                role: Role::Assistant,
                content: EasyInputContent::Text(text),
                phase: None,
            }
            .into(),
            Message::Reasoning(_) => {
                unreachable!("reasoning items are expanded before item conversion")
            }
            Message::Search(_) => {
                unreachable!("search items are expanded before item conversion")
            }
            Message::ToolCall {
                call_id,
                arguments,
                name,
            } => InputItem::Item(Item::FunctionCall(FunctionToolCall {
                call_id,
                arguments,
                namespace: None,
                name,
                id: None,
                status: Some(OutputStatus::Completed),
            })),
            Message::ToolCallResult {
                call_id,
                output,
                images,
                ..
            } => {
                let output = if images.is_empty() {
                    FunctionCallOutput::Text(output)
                } else {
                    let mut content = Vec::with_capacity(1 + images.len());
                    if !output.is_empty() {
                        content.push(InputContent::InputText(InputTextContent { text: output }));
                    }
                    for image in images {
                        content.push(InputContent::InputImage(InputImageContent {
                            detail: ImageDetail::Auto,
                            file_id: None,
                            image_url: Some(image.data_url()),
                        }));
                    }
                    FunctionCallOutput::Content(content)
                };

                InputItem::Item(Item::FunctionCallOutput(FunctionCallOutputItemParam {
                    call_id,
                    output,
                    id: None,
                    status: Some(OutputStatus::Completed),
                }))
            }
            Message::Compaction(_) => {
                unreachable!("compaction messages are expanded before item conversion")
            }
        }
    }

    fn user_input_item(input: UserInput) -> InputItem {
        if !input.has_images() {
            return EasyInputMessage::from(input.text()).into();
        }

        let mut content = Vec::with_capacity(input.parts().len() * 2);
        let mut image_index = 0_usize;

        for part in input.parts() {
            match part {
                InputPart::Text(text) if !text.is_empty() => {
                    content.push(InputContent::InputText(InputTextContent {
                        text: text.clone(),
                    }));
                }
                InputPart::Text(_) => {}
                InputPart::Image(image) => {
                    image_index += 1;
                    content.push(InputContent::InputText(InputTextContent {
                        text: format!("[Image {image_index}]"),
                    }));
                    content.push(InputContent::InputImage(InputImageContent {
                        detail: ImageDetail::Auto,
                        file_id: None,
                        image_url: Some(image.data_url()),
                    }));
                }
            }
        }

        EasyInputMessage {
            r#type: MessageType::Message,
            role: Role::User,
            content: EasyInputContent::ContentList(content),
            phase: None,
        }
        .into()
    }

    fn estimate_values(&self, values: &[Value]) -> anyhow::Result<usize> {
        self.estimate_values_with(&self.config.model, values)
    }

    /// Estimates values as the named model would tokenize them.
    pub(super) fn estimate_values_with(
        &self,
        model: &str,
        values: &[Value],
    ) -> anyhow::Result<usize> {
        if values.is_empty() {
            return Ok(0);
        }

        let mut values = values.to_vec();
        let image_count = values.iter_mut().map(redact_images).sum::<usize>();
        let input = serde_json::to_string(&values)?;
        let tokenizer = bpe_for_model(model).unwrap_or_else(|_| o200k_base_singleton());

        Ok(tokenizer
            .count_ordinary(&input)
            .saturating_add(image_count.saturating_mul(UNKNOWN_IMAGE_TOKENS)))
    }

    pub(super) fn estimate_messages(&self, messages: &[Message]) -> anyhow::Result<usize> {
        let (image_count, image_tokens) = messages
            .iter()
            .flat_map(|message| match message {
                Message::User(input) => input.images().collect::<Vec<_>>(),
                Message::ToolCallResult { images, .. } => images.iter().collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .fold((0_usize, 0_usize), |(count, tokens), image| {
                (
                    count.saturating_add(1),
                    tokens.saturating_add(image.estimated_tokens()),
                )
            });
        let estimate = self.estimate_values(&Self::input(messages)?)?;

        Ok(estimate
            .saturating_sub(image_count.saturating_mul(UNKNOWN_IMAGE_TOKENS))
            .saturating_add(image_tokens))
    }
}

impl TryFrom<OutputItem> for Message {
    type Error = anyhow::Error;

    fn try_from(value: OutputItem) -> Result<Self, Self::Error> {
        match value {
            OutputItem::Message(message) => {
                let text = message
                    .content
                    .into_iter()
                    .map(|o| match o {
                        OutputMessageContent::OutputText(text) => text.text,
                        OutputMessageContent::Refusal(text) => text.refusal,
                    })
                    .collect::<Vec<_>>()
                    .join("");

                Ok(Message::Assistant(text))
            }
            OutputItem::FunctionCall(FunctionToolCall {
                arguments,
                call_id,
                name,
                ..
            }) => Ok(Message::ToolCall {
                call_id,
                name,
                arguments,
            }),
            OutputItem::FunctionCallOutput(FunctionToolCallOutputResource {
                call_id,
                output,
                ..
            }) => {
                let text = match output {
                    FunctionCallOutput::Text(text) => text,
                    FunctionCallOutput::Content(_) => todo!(),
                };

                Ok(Message::ToolCallResult {
                    call_id,
                    output: text,
                    summary: None,
                    images: Vec::new(),
                })
            }
            OutputItem::Reasoning(reasoning) => {
                let item = OutputItem::Reasoning(reasoning);
                Ok(Message::Reasoning(serde_json::to_vec(&item)?))
            }
            OutputItem::WebSearchCall(call) => Ok(Message::Search(search(call)?)),
            _ => anyhow::bail!("Unsupported Message"),
        }
    }
}

fn search(call: WebSearchToolCall) -> anyhow::Result<Search> {
    let status = match call.status {
        WebSearchToolCallStatus::InProgress | WebSearchToolCallStatus::Searching => {
            SearchStatus::Running
        }
        WebSearchToolCallStatus::Completed => SearchStatus::Succeeded,
        WebSearchToolCallStatus::Failed => SearchStatus::Failed,
    };
    let action = call.action.as_ref().map(|action| match action {
        WebSearchToolCallAction::Search(search) => SearchAction::Query {
            query: search.query.clone(),
            sources: search
                .sources
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(|source| SearchSource::new(source.url.clone(), None))
                .collect(),
        },
        WebSearchToolCallAction::OpenPage(open) => SearchAction::Open {
            url: open.url.clone(),
        },
        WebSearchToolCallAction::Find(find) | WebSearchToolCallAction::FindInPage(find) => {
            SearchAction::Find {
                url: find.url.clone(),
                pattern: find.pattern.clone(),
            }
        }
    });
    let (id, state) = (
        call.id.clone(),
        serde_json::to_vec(&OutputItem::WebSearchCall(call))?,
    );

    Ok(Search::new(id, status, action, state))
}

/// `cache_write_tokens` (GPT-5.6 and later) is absent from the SDK's
/// `ResponseUsage`, so it must be read from the raw event JSON before
/// deserialization drops the unknown field.
pub(super) fn cache_write_tokens(event: &Value) -> Option<usize> {
    event
        .get("response")
        .and_then(|response| response.get("usage"))
        .and_then(|usage| usage.get("input_tokens_details"))
        .and_then(|details| details.get("cache_write_tokens"))
        .and_then(Value::as_u64)
        .map(|tokens| tokens as usize)
}

pub(super) fn patch(v: &mut Value) {
    match v {
        Value::Object(obj) => {
            // Some OpenAI-compatible gateways omit fields that `async-openai`
            // marks as required during deserialization: `sequence_number` on
            // `response.*` stream events, `logprobs` on text delta/done events,
            // `created_at`/`output` on `Response` objects, and
            // `input_tokens_details`/`output_tokens_details`/`total_tokens` on
            // `ResponseUsage` objects.
            if let Some(kind) = obj.get("type").and_then(Value::as_str).map(str::to_owned) {
                if kind.starts_with("response.") && !obj.contains_key("sequence_number") {
                    obj.insert("sequence_number".to_string(), json!(0));
                }
                if matches!(
                    kind.as_str(),
                    "response.output_text.delta" | "response.output_text.done"
                ) && !obj.contains_key("logprobs")
                {
                    obj.insert("logprobs".to_string(), json!([]));
                }
            }

            if obj.get("object").and_then(Value::as_str) == Some("response") {
                if !obj.contains_key("created_at") {
                    obj.insert("created_at".to_string(), json!(0));
                }
                if !obj.contains_key("output") {
                    obj.insert("output".to_string(), json!([]));
                }
            }

            if obj.contains_key("input_tokens") && obj.contains_key("output_tokens") {
                match obj.get_mut("input_tokens_details") {
                    Some(Value::Object(details)) => {
                        if !details.contains_key("cached_tokens") {
                            details.insert("cached_tokens".to_string(), json!(0));
                        }
                    }
                    _ => {
                        obj.insert(
                            "input_tokens_details".to_string(),
                            json!({ "cached_tokens": 0 }),
                        );
                    }
                }
                match obj.get_mut("output_tokens_details") {
                    Some(Value::Object(details)) => {
                        if !details.contains_key("reasoning_tokens") {
                            details.insert("reasoning_tokens".to_string(), json!(0));
                        }
                    }
                    _ => {
                        obj.insert(
                            "output_tokens_details".to_string(),
                            json!({ "reasoning_tokens": 0 }),
                        );
                    }
                }
                if !obj.contains_key("total_tokens") {
                    let input = obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let output = obj
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    obj.insert("total_tokens".to_string(), json!(input + output));
                }
            }

            if obj.contains_key("text") && !obj.contains_key("annotations") {
                obj.insert("annotations".to_string(), json!([]));
            }

            for value in obj.values_mut() {
                patch(value)
            }
        }
        Value::Array(arr) => {
            for value in arr.iter_mut() {
                patch(value)
            }
        }
        _ => {}
    }
}

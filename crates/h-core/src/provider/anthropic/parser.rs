//! Incremental parser turning Anthropic stream events into provider signals.

use std::collections::HashMap;

use anthropic_rust_sdk::RawMessageStreamEvent;
use serde_json::{Map, Value, json};

use crate::{
    context::{Search, SearchAction, SearchSource, SearchStatus},
    event::{CompletedReason, ProviderSignal, Usage},
    tool::ToolCall,
};

#[derive(Default)]
pub(super) struct EventParser {
    blocks: HashMap<usize, BlockState>,
    searches: HashMap<String, Value>,
    stop_reason: Option<String>,
    saw_tool_call: bool,
    /// The request's input tokens, reported at `message_start`. Anthropic
    /// splits usage across events, so both halves must be joined before the
    /// completed signal fires. `input_tokens` is the uncached portion only;
    /// cache reads and writes are reported separately and count as input.
    input_tokens: Option<u64>,
    /// The cumulative output tokens of the finished response, reported at
    /// `message_delta`.
    output_tokens: Option<u64>,
    /// Input tokens served from the cache, when the request hit one.
    cache_read_tokens: Option<u64>,
    /// Input tokens written into the cache, when the request created an entry.
    cache_write_tokens: Option<u64>,
}

struct BlockState {
    block: Value,
    input_json: String,
}

/// The total input of an Anthropic request: `input_tokens` counts only the
/// uncached portion, while cached reads and cache writes are reported in
/// their own fields. All three together are what the provider processed.
fn usage_input_tokens(usage: &Value) -> u64 {
    let input = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_creation = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    input
        .saturating_add(cache_creation)
        .saturating_add(cache_read)
}

impl EventParser {
    pub(super) fn push(
        &mut self,
        event: RawMessageStreamEvent,
    ) -> anyhow::Result<Vec<ProviderSignal>> {
        match event.event_type.as_str() {
            "content_block_start" => self.start(event.fields),
            "content_block_delta" => self.delta(event.fields),
            "content_block_stop" => self.stop(event.fields),
            "message_start" => {
                let usage = event
                    .fields
                    .get("message")
                    .and_then(|message| message.get("usage"));
                self.input_tokens = usage.map(usage_input_tokens);
                self.cache_read_tokens = usage
                    .and_then(|usage| usage.get("cache_read_input_tokens"))
                    .and_then(Value::as_u64);
                self.cache_write_tokens = usage
                    .and_then(|usage| usage.get("cache_creation_input_tokens"))
                    .and_then(Value::as_u64);

                Ok(Vec::new())
            }
            "message_delta" => {
                self.stop_reason = event
                    .fields
                    .get("delta")
                    .and_then(|delta| delta.get("stop_reason"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.output_tokens = event
                    .fields
                    .get("usage")
                    .and_then(|usage| usage.get("output_tokens"))
                    .and_then(Value::as_u64);

                Ok(Vec::new())
            }
            "message_stop" => {
                let need_call =
                    self.stop_reason.as_deref() == Some("tool_use") || self.saw_tool_call;
                let usage = match (self.input_tokens, self.output_tokens) {
                    (Some(input), Some(output)) => Some(Usage {
                        input_tokens: input as usize,
                        output_tokens: output as usize,
                        cached_tokens: self.cache_read_tokens.map(|tokens| tokens as usize),
                        cache_write_tokens: self.cache_write_tokens.map(|tokens| tokens as usize),
                    }),
                    _ => None,
                };

                Ok(vec![ProviderSignal::Completed {
                    reason: if need_call {
                        CompletedReason::NeedCall
                    } else {
                        CompletedReason::Final
                    },
                    usage,
                }])
            }
            "error" => {
                let error = event.fields.get("error").unwrap_or(&event.fields);
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic stream error");

                anyhow::bail!(message.to_owned())
            }
            _ => Ok(Vec::new()),
        }
    }

    fn start(&mut self, fields: Value) -> anyhow::Result<Vec<ProviderSignal>> {
        let index = index(&fields);
        let content = fields
            .get("content_block")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("content_block_start is missing content_block"))?;
        let text = content
            .get("text")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(|text| ProviderSignal::TextDelta(text.to_owned()));

        self.blocks.insert(
            index,
            BlockState {
                block: content,
                input_json: String::new(),
            },
        );

        Ok(text.into_iter().collect())
    }

    fn delta(&mut self, fields: Value) -> anyhow::Result<Vec<ProviderSignal>> {
        let (index, delta) = (
            index(&fields),
            fields
                .get("delta")
                .ok_or_else(|| anyhow::anyhow!("content_block_delta is missing delta"))?,
        );
        let kind = delta
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(state) = self.blocks.get_mut(&index) else {
            anyhow::bail!("content block delta references unknown index {index}")
        };

        match kind {
            "text_delta" => {
                let text = delta
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                append_field(&mut state.block, "text", text);

                Ok(vec![ProviderSignal::TextDelta(text.to_owned())])
            }
            "thinking_delta" => {
                let thinking = delta
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                append_field(&mut state.block, "thinking", thinking);

                Ok(Vec::new())
            }
            "signature_delta" => {
                let signature = delta
                    .get("signature")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                append_field(&mut state.block, "signature", signature);

                Ok(Vec::new())
            }
            "input_json_delta" => {
                let partial = delta
                    .get("partial_json")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                state.input_json.push_str(partial);

                Ok(Vec::new())
            }
            _ => Ok(Vec::new()),
        }
    }

    fn stop(&mut self, fields: Value) -> anyhow::Result<Vec<ProviderSignal>> {
        let index = index(&fields);
        let Some(mut state) = self.blocks.remove(&index) else {
            anyhow::bail!("content block stop references unknown index {index}")
        };
        let kind = state
            .block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();

        if !state.input_json.trim().is_empty() {
            let input = serde_json::from_str::<Value>(&state.input_json)?;
            object_mut(&mut state.block)?.insert("input".to_owned(), input);
        }

        match kind.as_str() {
            "thinking" | "redacted_thinking" => Ok(vec![ProviderSignal::Reasoning(
                serde_json::to_vec(&state.block)?,
            )]),
            "tool_use" => {
                let (id, name) = (
                    required_str(&state.block, "id")?,
                    required_str(&state.block, "name")?,
                );
                let input = state
                    .block
                    .get("input")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                self.saw_tool_call = true;

                tracing::info!(
                    event = "provider.tool_call.requested",
                    provider = "anthropic",
                    tool_name = name
                );

                Ok(vec![ProviderSignal::ToolCallStarted(ToolCall::new(
                    id, name, input,
                ))])
            }
            "server_tool_use" => self.start_search(state.block),
            "web_search_tool_result" => self.finish_search(state.block),
            _ => Ok(Vec::new()),
        }
    }

    fn start_search(&mut self, block: Value) -> anyhow::Result<Vec<ProviderSignal>> {
        let (id, name) = (required_str(&block, "id")?, required_str(&block, "name")?);
        if name != "web_search" {
            return Ok(Vec::new());
        }

        let action = search_action(&block);
        let state = serde_json::to_vec(&vec![block.clone()])?;
        self.searches.insert(id.clone(), block);

        Ok(vec![ProviderSignal::Search(Search::new(
            id,
            SearchStatus::Running,
            action,
            state,
        ))])
    }

    fn finish_search(&mut self, result: Value) -> anyhow::Result<Vec<ProviderSignal>> {
        let id = required_str(&result, "tool_use_id")?;
        let Some(request) = self.searches.remove(&id) else {
            anyhow::bail!("web search result references unknown tool use {id}")
        };
        let status = if result.get("is_error").and_then(Value::as_bool) == Some(true)
            || result
                .get("content")
                .and_then(|content| content.get("type"))
                .and_then(Value::as_str)
                == Some("web_search_tool_result_error")
        {
            SearchStatus::Failed
        } else {
            SearchStatus::Succeeded
        };
        let action = search_action(&request).map(|action| match action {
            SearchAction::Query { query, .. } => SearchAction::Query {
                query,
                sources: search_sources(&result),
            },
            action => action,
        });
        let state = serde_json::to_vec(&vec![request, result])?;

        Ok(vec![ProviderSignal::Search(Search::new(
            id, status, action, state,
        ))])
    }
}

fn index(fields: &Value) -> usize {
    fields.get("index").and_then(Value::as_u64).unwrap_or(0) as usize
}

fn required_str(value: &Value, key: &str) -> anyhow::Result<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("content block is missing {key}"))
}

fn object_mut(value: &mut Value) -> anyhow::Result<&mut Map<String, Value>> {
    value
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("content block is not an object"))
}

fn append_field(value: &mut Value, key: &str, addition: &str) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let current = object.get(key).and_then(Value::as_str).unwrap_or_default();
    let combined = format!("{current}{addition}");

    object.insert(key.to_owned(), Value::String(combined));
}

fn search_action(block: &Value) -> Option<SearchAction> {
    let input = block.get("input")?;
    let query = input
        .get("query")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            let queries = input.get("queries")?.as_array()?;
            let queries = queries.iter().filter_map(Value::as_str).collect::<Vec<_>>();

            (!queries.is_empty()).then(|| queries.join(" | "))
        })?;

    Some(SearchAction::Query {
        query,
        sources: Vec::new(),
    })
}

fn search_sources(block: &Value) -> Vec<SearchSource> {
    block
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|result| {
            let url = result.get("url").and_then(Value::as_str)?;
            let title = result
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned);

            Some(SearchSource::new(url, title))
        })
        .collect()
}

//! Tests for the Anthropic provider.

use super::*;
use crate::{
    config::ReasoningEffort,
    context::{SearchAction, SearchStatus},
    event::{CompletedReason, ModelSignal, Usage},
};
use anthropic_rust_sdk::RawMessageStreamEvent;

fn event(event_type: &str, fields: Value) -> RawMessageStreamEvent {
    RawMessageStreamEvent {
        event_type: event_type.to_owned(),
        fields,
    }
}

fn start(index: usize, block: Value) -> RawMessageStreamEvent {
    event(
        "content_block_start",
        json!({
            "index": index,
            "content_block": block,
        }),
    )
}

fn delta(index: usize, delta: Value) -> RawMessageStreamEvent {
    event(
        "content_block_delta",
        json!({
            "index": index,
            "delta": delta,
        }),
    )
}

fn stop(index: usize) -> RawMessageStreamEvent {
    event("content_block_stop", json!({ "index": index }))
}

#[test]
fn conversation_preserves_anthropic_reasoning_and_tool_order() {
    let reasoning = json!({
        "type": "thinking",
        "thinking": "inspect both files",
        "signature": "signed",
    });
    let messages = vec![
        Message::System("system prompt".to_owned()),
        Message::User("inspect".into()),
        Message::Reasoning(serde_json::to_vec(&reasoning).unwrap()),
        Message::Assistant("I will inspect both files.".to_owned()),
        Message::ToolCall {
            call_id: "call-1".to_owned(),
            name: "read_file".to_owned(),
            arguments: r#"{"path":"src/main.rs"}"#.to_owned(),
        },
        Message::ToolCall {
            call_id: "call-2".to_owned(),
            name: "read_file".to_owned(),
            arguments: r#"{"path":"src/lib.rs"}"#.to_owned(),
        },
        Message::ToolCallResult {
            call_id: "call-1".to_owned(),
            output: "main result".to_owned(),
            summary: None,
            images: Vec::new(),
        },
        Message::ToolCallResult {
            call_id: "call-2".to_owned(),
            output: "lib result".to_owned(),
            summary: None,
            images: Vec::new(),
        },
    ];

    let (system, conversation) = conversation(&messages).unwrap();

    assert_eq!(system, [ContentBlockParam::text("system prompt")]);
    assert_eq!(conversation.len(), 3);
    assert_eq!(conversation[0].role, Role::User);
    assert_eq!(conversation[1].role, Role::Assistant);
    assert_eq!(conversation[2].role, Role::User);

    let MessageContent::Blocks(assistant) = &conversation[1].content else {
        panic!("assistant content should use blocks");
    };
    assert_eq!(
        assistant
            .iter()
            .map(|block| block.block_type.as_str())
            .collect::<Vec<_>>(),
        ["thinking", "text", "tool_use", "tool_use"]
    );
    assert_eq!(assistant[0].fields["signature"], "signed");
    assert_eq!(assistant[2].fields["id"], "call-1");
    assert_eq!(assistant[3].fields["id"], "call-2");

    let MessageContent::Blocks(results) = &conversation[2].content else {
        panic!("tool results should use blocks");
    };
    assert_eq!(results[0].fields["tool_use_id"], "call-1");
    assert_eq!(results[1].fields["tool_use_id"], "call-2");
}

#[test]
fn tool_results_with_images_serialize_as_multimodal_content_blocks() {
    let image = crate::input::Image::new("image/png", [1, 2, 3], 64, 64).unwrap();
    let messages = [
        Message::User("inspect screenshot".into()),
        Message::ToolCall {
            call_id: "call-img".to_owned(),
            name: "read_file".to_owned(),
            arguments: r#"{"path":"shot.png"}"#.to_owned(),
        },
        Message::ToolCallResult {
            call_id: "call-img".to_owned(),
            output: r#"{"image":{"media_type":"image/png","width":64,"height":64}}"#.to_owned(),
            summary: None,
            images: vec![image],
        },
    ];

    let (_, conversation) = conversation(&messages).unwrap();
    let MessageContent::Blocks(results) = &conversation[2].content else {
        panic!("tool results should use blocks");
    };
    assert_eq!(results[0].block_type, "tool_result");
    let content = results[0].fields["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["source"]["type"], "base64");
    assert_eq!(content[1]["source"]["media_type"], "image/png");
}

#[test]
fn thinking_deltas_are_saved_with_their_signature() {
    let mut parser = EventParser::default();

    assert!(
        parser
            .push(start(
                0,
                json!({
                    "type": "thinking",
                    "thinking": "",
                    "signature": "",
                }),
            ))
            .unwrap()
            .is_empty()
    );
    parser
        .push(delta(
            0,
            json!({ "type": "thinking_delta", "thinking": "inspect" }),
        ))
        .unwrap();
    parser
        .push(delta(
            0,
            json!({ "type": "signature_delta", "signature": "signed" }),
        ))
        .unwrap();

    let signals = parser.push(stop(0)).unwrap();
    let [ModelSignal::Reasoning(state)] = signals.as_slice() else {
        panic!("expected one reasoning signal");
    };
    let block = serde_json::from_slice::<Value>(state).unwrap();

    assert_eq!(block["type"], "thinking");
    assert_eq!(block["thinking"], "inspect");
    assert_eq!(block["signature"], "signed");
}

#[test]
fn tool_json_deltas_emit_one_complete_call() {
    let mut parser = EventParser::default();

    parser
        .push(start(
            1,
            json!({
                "type": "tool_use",
                "id": "call-1",
                "name": "read_file",
                "input": {},
            }),
        ))
        .unwrap();
    parser
        .push(delta(
            1,
            json!({
                "type": "input_json_delta",
                "partial_json": "{\"path\":",
            }),
        ))
        .unwrap();
    parser
        .push(delta(
            1,
            json!({
                "type": "input_json_delta",
                "partial_json": "\"src/main.rs\"}",
            }),
        ))
        .unwrap();

    let signals = parser.push(stop(1)).unwrap();
    let [ModelSignal::ToolCallStarted(call)] = signals.as_slice() else {
        panic!("expected one tool call");
    };

    assert_eq!(call.id().as_str(), "call-1");
    assert_eq!(call.name(), "read_file");
    assert_eq!(call.arguments(), &json!({ "path": "src/main.rs" }));
}

#[test]
fn search_blocks_emit_running_and_completed_searches() {
    let mut parser = EventParser::default();
    let request = json!({
        "type": "server_tool_use",
        "id": "search-1",
        "name": "web_search",
        "input": {
            "queries": ["Rust streams", "Anthropic SSE"],
        },
    });
    let result = json!({
        "type": "web_search_tool_result",
        "tool_use_id": "search-1",
        "content": [
            {
                "type": "web_search_result",
                "url": "https://example.com/rust",
                "title": "Rust streams",
            },
            {
                "type": "web_search_result",
                "url": "https://example.com/sse",
                "title": "SSE",
            }
        ],
    });

    parser.push(start(2, request.clone())).unwrap();
    let running = parser.push(stop(2)).unwrap();
    parser.push(start(3, result.clone())).unwrap();
    let completed = parser.push(stop(3)).unwrap();

    let [ModelSignal::Search(running)] = running.as_slice() else {
        panic!("expected a running search");
    };
    assert_eq!(running.status(), SearchStatus::Running);

    let [ModelSignal::Search(completed)] = completed.as_slice() else {
        panic!("expected a completed search");
    };
    assert_eq!(completed.status(), SearchStatus::Succeeded);
    assert!(matches!(
        completed.action(),
        Some(SearchAction::Query { query, sources })
            if query == "Rust streams | Anthropic SSE"
                && sources.len() == 2
                && sources[0].url() == "https://example.com/rust"
    ));
    assert_eq!(
        serde_json::from_slice::<Vec<Value>>(completed.state()).unwrap(),
        [request, result]
    );
}

#[test]
fn message_stop_uses_the_anthropic_stop_reason() {
    let mut parser = EventParser::default();
    parser
        .push(event(
            "message_delta",
            json!({ "delta": { "stop_reason": "tool_use" } }),
        ))
        .unwrap();

    let signals = parser.push(event("message_stop", json!({}))).unwrap();

    assert!(matches!(
        signals.as_slice(),
        [ModelSignal::Completed {
            reason: CompletedReason::NeedCall,
            usage: None,
        }]
    ));
}

#[test]
fn completed_carries_usage_split_across_start_and_delta() {
    let mut parser = EventParser::default();
    parser
        .push(event(
            "message_start",
            json!({
                "message": {
                    "usage": {
                        "input_tokens": 100,
                        "cache_creation_input_tokens": 20,
                        "cache_read_input_tokens": 500,
                    },
                },
            }),
        ))
        .unwrap();
    parser
        .push(event(
            "message_delta",
            json!({
                "delta": { "stop_reason": "end_turn" },
                "usage": { "output_tokens": 42 },
            }),
        ))
        .unwrap();

    let signals = parser.push(event("message_stop", json!({}))).unwrap();

    // The uncached input, cache writes, and cache reads are all input the
    // provider processed; output arrives separately at message_delta, and
    // the cache split is carried alongside.
    assert!(matches!(
        signals.as_slice(),
        [ModelSignal::Completed {
            reason: CompletedReason::Final,
            usage: Some(Usage {
                input_tokens: 620,
                output_tokens: 42,
                cached_tokens: Some(500),
                cache_write_tokens: Some(20),
            }),
        }]
    ));
}

#[test]
fn missing_usage_leaves_the_completed_signal_without_one() {
    let mut parser = EventParser::default();

    let signals = parser.push(event("message_stop", json!({}))).unwrap();

    assert!(matches!(
        signals.as_slice(),
        [ModelSignal::Completed {
            reason: CompletedReason::Final,
            usage: None,
        }]
    ));
}

#[test]
fn error_events_surface_the_upstream_message() {
    let mut parser = EventParser::default();
    let error = parser
        .push(event(
            "error",
            json!({
                "error": {
                    "type": "overloaded_error",
                    "message": "server overloaded",
                }
            }),
        ))
        .unwrap_err();

    assert_eq!(error.to_string(), "server overloaded");
}

#[test]
fn thinking_configuration_tracks_reasoning_effort() {
    assert_eq!(
        thinking(ReasoningEffort::None),
        json!({ "type": "disabled" })
    );
    assert_eq!(thinking(ReasoningEffort::Medium)["budget_tokens"], 4_096);
    assert_eq!(thinking(ReasoningEffort::Max)["budget_tokens"], 16_384);
}

#[test]
fn set_thinking_effort_updates_accessor_and_subsequent_requests() {
    let provider = AnthropicModel::from_config(AnthropicModelConfig::new(
        "https://example.com",
        Some("key".to_owned()),
        None,
        "claude-sonnet",
        ReasoningEffort::Low,
    ))
    .unwrap();

    assert_eq!(provider.thinking_effort(), Some("low"));

    provider.set_thinking_effort(ReasoningEffort::High).unwrap();
    assert_eq!(provider.thinking_effort(), Some("high"));

    let request = provider
        .request(&[Message::User("hello".into())])
        .unwrap();
    assert_eq!(
        request.thinking,
        Some(json!({ "type": "enabled", "budget_tokens": 8_192 }))
    );

    provider.set_thinking_effort(ReasoningEffort::None).unwrap();
    assert_eq!(provider.thinking_effort(), Some("none"));

    let request = provider
        .request(&[Message::User("hello".into())])
        .unwrap();
    assert_eq!(request.thinking, Some(json!({ "type": "disabled" })));
}

#[test]
fn tool_schemas_are_sanitized_before_registration() {
    let tool = AnthropicModel::compile_tool(ToolDefinition {
        name: "get_outgoing_calls".to_owned(),
        description: "Get outgoing calls.".to_owned(),
        arguments: json!({
            "type": "object",
            "properties": {
                "item": {
                    "description": "The call hierarchy item."
                }
            },
            "required": ["item"]
        }),
    })
    .unwrap();

    assert_eq!(tool["input_schema"]["properties"]["item"]["type"], "object");
}

#[test]
fn compact_runs_on_the_configured_compact_model_when_set() {
    let provider = AnthropicModel::from_config(
        AnthropicModelConfig::new(
            "https://example.com",
            Some("key".to_owned()),
            None,
            "main-model",
            ReasoningEffort::Medium,
        )
        .with_compact_model("compact-model"),
    )
    .unwrap();

    let request = provider
        .compact_request(&[Message::User("inspect the project".into())])
        .unwrap();

    assert_eq!(request.model, "compact-model");
    assert_eq!(provider.config.compact_model(), "compact-model");
}

#[test]
fn compact_falls_back_to_the_conversation_model_when_unset() {
    let provider = AnthropicModel::from_config(AnthropicModelConfig::new(
        "https://example.com",
        Some("key".to_owned()),
        None,
        "main-model",
        ReasoningEffort::Medium,
    ))
    .unwrap();

    let request = provider
        .compact_request(&[Message::User("inspect the project".into())])
        .unwrap();

    assert_eq!(request.model, "main-model");
    assert_eq!(provider.config.compact_model(), "main-model");
}

#[test]
fn compacted_state_replays_as_a_marked_user_message() {
    let state = AnthropicModel::compaction("Continue implementing the provider.").unwrap();
    let messages = vec![
        Message::System("system prompt".to_owned()),
        Message::Compaction(Compaction::new(state, Some(42))),
        Message::Assistant("Continuing now.".to_owned()),
    ];

    let (system, conversation) = conversation(&messages).unwrap();

    assert_eq!(system, [ContentBlockParam::text("system prompt")]);
    assert_eq!(conversation.len(), 2);
    assert_eq!(conversation[0].role, Role::User);
    assert_eq!(conversation[1].role, Role::Assistant);
    let MessageContent::Blocks(summary) = &conversation[0].content else {
        panic!("compaction should use content blocks");
    };
    assert!(
        summary[0].fields["text"]
            .as_str()
            .unwrap()
            .contains("<context_summary>\nContinue implementing the provider.")
    );
}

#[test]
fn tool_free_stream_request_keeps_historical_tool_pairs_without_advertising_tools() {
    let model = AnthropicModel::from_config_without_builtin_tools(AnthropicModelConfig::new(
        "https://example.test",
        Some("test".into()),
        None,
        "test-model",
        ReasoningEffort::None,
    ))
    .unwrap();
    let input = [
        Message::User("inspect this".into()),
        Message::ToolCall {
            call_id: "call-1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        },
        Message::ToolCallResult {
            call_id: "call-1".into(),
            output: "historical result".into(),
            summary: None,
            images: vec![],
        },
        Message::User("explain the result".into()),
    ];
    let request = serde_json::to_value(model.request(&input).unwrap()).unwrap();
    assert!(request.get("tools").is_none());
    assert!(request.get("tool_choice").is_none());
    assert_eq!(request["messages"][1]["content"][0]["type"], "tool_use");
    assert_eq!(request["messages"][2]["content"][0]["type"], "tool_result");
}

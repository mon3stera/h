//! Message conversion, stream signal and token estimation tests.

use super::*;
use crate::{
    context::{SearchAction, SearchSource, SearchStatus},
    event::{CompletedReason, Usage},
    input::{Image, InputPart, UserInput},
};
use async_openai::types::responses::OutputItem;

#[test]
fn tokenizer_estimates_requests_and_outputs_locally() {
    let provider = provider(ReasoningEffort::High);
    let messages = [
        Message::System("You are a coding agent.".to_owned()),
        Message::User("Inspect the repository.".into()),
    ];
    let (empty_request, request, output) = (
        provider.estimate_request_tokens(&[]).unwrap().unwrap(),
        provider
            .estimate_request_tokens(&messages)
            .unwrap()
            .unwrap(),
        provider.estimate_output_tokens(&messages).unwrap().unwrap(),
    );

    assert!(empty_request > 0, "registered tools occupy request context");
    assert!(request > empty_request, "message text must add tokens");
    assert!(
        request > output,
        "output estimates exclude request-only tools"
    );
}

#[test]
fn image_inputs_keep_order_and_stable_labels() {
    let input = UserInput::new(vec![
        InputPart::Text("compare ".to_owned()),
        InputPart::Image(Image::new("image/png", [1, 2, 3], 32, 32).unwrap()),
        InputPart::Text(" with ".to_owned()),
        InputPart::Image(Image::new("image/jpeg", [4, 5, 6], 64, 32).unwrap()),
    ]);

    let values = OpenAIModel::input(&[Message::User(input)]).unwrap();
    let content = values[0]["content"].as_array().unwrap();

    assert_eq!(content.len(), 6);
    assert_eq!(
        content[0],
        json!({ "type": "input_text", "text": "compare " })
    );
    assert_eq!(
        content[1],
        json!({ "type": "input_text", "text": "[Image 1]" })
    );
    assert_eq!(content[2]["type"], "input_image");
    assert_eq!(content[2]["detail"], "auto");
    assert!(
        content[2]["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    assert_eq!(
        content[3],
        json!({ "type": "input_text", "text": " with " })
    );
    assert_eq!(
        content[4],
        json!({ "type": "input_text", "text": "[Image 2]" })
    );
    assert!(
        content[5]["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/jpeg;base64,")
    );
}

#[test]
fn base64_payload_is_not_tokenized_as_text() {
    let provider = provider(ReasoningEffort::High);
    let small = UserInput::from_text_and_images(
        "inspect".to_owned(),
        vec![Image::new("image/png", vec![0; 16], 64, 64).unwrap()],
    );
    let large = UserInput::from_text_and_images(
        "inspect".to_owned(),
        vec![Image::new("image/png", vec![0; 100_000], 64, 64).unwrap()],
    );
    let (small, large) = (
        provider
            .estimate_output_tokens(&[Message::User(small)])
            .unwrap(),
        provider
            .estimate_output_tokens(&[Message::User(large)])
            .unwrap(),
    );

    assert_eq!(small, large);
}

#[test]
fn compacted_windows_are_expanded_without_pruning_items() {
    let compacted = json!([
        {
            "id": "msg-1",
            "type": "message",
            "status": "completed",
            "content": [{"type": "input_text", "text": "old prompt"}],
            "role": "user"
        },
        {
            "id": "cmp-1",
            "type": "compaction",
            "encrypted_content": "opaque"
        }
    ]);
    let messages = [
        Message::System("instructions".to_owned()),
        Message::Compaction(Compaction::new(
            serde_json::to_vec(&compacted).unwrap(),
            None,
        )),
        Message::User("new prompt".into()),
    ];

    let input = OpenAIModel::input(&messages).unwrap();

    assert_eq!(input.len(), 4);
    assert_eq!(input[1], compacted[0]);
    assert_eq!(input[2], compacted[1]);
    assert_eq!(input[3]["role"], "user");
    assert_eq!(input[3]["content"], "new prompt");
}

#[test]
fn reasoning_items_are_replayed_before_their_tool_calls_and_results() {
    let reasoning = json!({
        "type": "reasoning",
        "id": "rs-1",
        "summary": [],
        "encrypted_content": "opaque",
        "status": "completed"
    });
    let messages = [
        Message::Reasoning(serde_json::to_vec(&reasoning).unwrap()),
        Message::ToolCall {
            call_id: "call-1".to_owned(),
            name: "read_file".to_owned(),
            arguments: "{\"path\":\"src/main.rs\"}".to_owned(),
        },
        Message::ToolCall {
            call_id: "call-2".to_owned(),
            name: "read_file".to_owned(),
            arguments: "{\"path\":\"src/lib.rs\"}".to_owned(),
        },
        Message::ToolCallResult {
            call_id: "call-1".to_owned(),
            output: "{\"content\":\"fn main() {}\"}".to_owned(),
            summary: None,
            images: Vec::new(),
        },
        Message::ToolCallResult {
            call_id: "call-2".to_owned(),
            output: "{\"content\":\"pub mod agent;\"}".to_owned(),
            summary: None,
            images: Vec::new(),
        },
    ];

    let input = OpenAIModel::input(&messages).unwrap();

    assert_eq!(input.len(), 5);
    assert_eq!(input[0], reasoning);
    assert_eq!(input[1]["type"], "function_call");
    assert_eq!(input[1]["call_id"], "call-1");
    assert_eq!(input[2]["type"], "function_call");
    assert_eq!(input[2]["call_id"], "call-2");
    assert_eq!(input[3]["type"], "function_call_output");
    assert_eq!(input[3]["call_id"], "call-1");
    assert_eq!(input[4]["type"], "function_call_output");
    assert_eq!(input[4]["call_id"], "call-2");
}

#[test]
fn tool_call_results_with_images_emit_multimodal_function_call_output() {
    let image = Image::new("image/png", [1, 2, 3], 64, 64).unwrap();
    let messages = [Message::ToolCallResult {
        call_id: "call-img".to_owned(),
        output: r#"{"image":{"media_type":"image/png","width":64,"height":64}}"#.to_owned(),
        summary: None,
        images: vec![image],
    }];

    let input = OpenAIModel::input(&messages).unwrap();
    assert_eq!(input.len(), 1);
    assert_eq!(input[0]["type"], "function_call_output");
    assert_eq!(input[0]["call_id"], "call-img");

    let output = input[0]["output"].as_array().unwrap();
    assert_eq!(output.len(), 2);
    assert_eq!(output[0]["type"], "input_text");
    assert_eq!(output[1]["type"], "input_image");
    assert!(
        output[1]["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
}

#[test]
fn search_items_are_replayed_with_their_provider_state() {
    let item = json!({
        "type": "web_search_call",
        "id": "ws-1",
        "status": "completed",
        "action": {
            "type": "search",
            "query": "Rust async runtimes",
            "sources": [
                { "type": "url", "url": "https://tokio.rs" }
            ]
        }
    });
    let output = serde_json::from_value::<OutputItem>(item.clone()).unwrap();
    let message = Message::try_from(output).unwrap();

    let input = OpenAIModel::input(&[message]).unwrap();

    assert_eq!(input, [item]);
}

#[test]
fn completed_reasoning_items_emit_an_opaque_reasoning_signal() {
    let reasoning = json!({
        "type": "reasoning",
        "id": "rs-1",
        "summary": [],
        "encrypted_content": "opaque",
        "status": "completed"
    });
    let event = serde_json::from_value::<ResponseStreamEvent>(json!({
        "type": "response.output_item.done",
        "sequence_number": 3,
        "output_index": 0,
        "item": reasoning.clone()
    }))
    .unwrap();
    let signal = OpenAIModel::signal(event).unwrap();

    assert!(matches!(
        signal,
        ModelSignal::Reasoning(item)
            if serde_json::from_slice::<Value>(&item).unwrap() == reasoning
    ));
}

#[test]
fn completed_search_items_emit_a_search_signal_with_sources() {
    let item = json!({
        "type": "web_search_call",
        "id": "ws-1",
        "status": "completed",
        "action": {
            "type": "search",
            "query": "Rust async runtimes",
            "sources": [
                { "type": "url", "url": "https://tokio.rs" },
                { "type": "url", "url": "https://async.rs" }
            ]
        }
    });
    let event = serde_json::from_value::<ResponseStreamEvent>(json!({
        "type": "response.output_item.done",
        "sequence_number": 3,
        "output_index": 0,
        "item": item.clone()
    }))
    .unwrap();
    let signal = OpenAIModel::signal(event).unwrap();

    let ModelSignal::Search(search) = signal else {
        panic!("expected a search signal");
    };
    assert_eq!(search.id(), "ws-1");
    assert_eq!(search.status(), SearchStatus::Succeeded);
    assert_eq!(
        serde_json::from_slice::<Value>(search.state()).unwrap(),
        item
    );
    assert!(matches!(
        search.action(),
        Some(SearchAction::Query { query, sources })
            if query == "Rust async runtimes"
                && sources.iter().map(SearchSource::url).collect::<Vec<_>>()
                    == ["https://tokio.rs", "https://async.rs"]
    ));
}

#[test]
fn completed_events_carry_the_reported_usage() {
    let event = serde_json::from_value::<ResponseStreamEvent>(json!({
        "type": "response.completed",
        "sequence_number": 1,
        "response": {
            "id": "resp-1",
            "object": "response",
            "created_at": 0,
            "model": "test-model",
            "status": "completed",
            "output": [],
            "usage": {
                "input_tokens": 1234,
                "input_tokens_details": { "cached_tokens": 0 },
                "output_tokens": 56,
                "output_tokens_details": { "reasoning_tokens": 0 },
                "total_tokens": 1290
            }
        }
    }))
    .unwrap();
    let signal = OpenAIModel::signal(event).unwrap();

    assert!(matches!(
        signal,
        ModelSignal::Completed {
            reason: CompletedReason::Final,
            usage: Some(Usage {
                input_tokens: 1234,
                output_tokens: 56,
                cached_tokens: Some(0),
                cache_write_tokens: None,
            }),
        }
    ));
}

#[test]
fn cache_write_tokens_is_read_from_the_raw_event() {
    let completed = json!({
        "type": "response.completed",
        "response": {
            "usage": {
                "input_tokens_details": { "cache_write_tokens": 42 },
            },
        },
    });
    assert_eq!(cache_write_tokens(&completed), Some(42));

    assert_eq!(
        cache_write_tokens(&json!({"type": "response.output_item.done"})),
        None
    );
    assert_eq!(
        cache_write_tokens(&json!({"type": "response.completed", "response": {"usage": {}}})),
        None
    );
}

#[test]
fn completed_events_without_usage_leave_the_signal_without_one() {
    let event = serde_json::from_value::<ResponseStreamEvent>(json!({
        "type": "response.completed",
        "sequence_number": 1,
        "response": {
            "id": "resp-1",
            "object": "response",
            "created_at": 0,
            "model": "test-model",
            "status": "completed",
            "output": [],
        }
    }))
    .unwrap();
    let signal = OpenAIModel::signal(event).unwrap();

    assert!(matches!(
        signal,
        ModelSignal::Completed {
            reason: CompletedReason::Final,
            usage: None,
        }
    ));
}

#[test]
fn patch_fills_missing_sequence_number_and_logprobs_for_gateway_events() {
    let raw_events = vec![
        json!({
            "type": "response.created",
            "response": {
                "id": "resp_1",
                "created_at": 1796708018,
                "model": "gemini-4-neon",
                "object": "response",
                "output": [],
                "parallel_tool_calls": true,
                "tool_choice": "auto",
                "tools": [],
                "status": "in_progress"
            }
        }),
        json!({
            "type": "response.in_progress",
            "response": {
                "id": "resp_1",
                "created_at": 1796708018,
                "model": "gemini-4-neon",
                "object": "response",
                "output": [],
                "status": "in_progress"
            }
        }),
        json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "status": "in_progress",
                "content": []
            }
        }),
        json!({
            "type": "response.content_part.added",
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "part": { "type": "output_text", "text": "", "annotations": [] }
        }),
        json!({
            "type": "response.output_text.delta",
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "delta": "OK"
        }),
        json!({
            "type": "response.output_text.done",
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "text": "OK"
        }),
        json!({
            "type": "response.content_part.done",
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "part": { "type": "output_text", "text": "OK", "annotations": [] }
        }),
        json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_1",
            "output_index": 1,
            "delta": "{}"
        }),
        json!({
            "type": "response.function_call_arguments.done",
            "item_id": "fc_1",
            "output_index": 1,
            "arguments": "{}"
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "sequence_number": 7,
            "item": {
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call_1",
                "name": "get_time",
                "status": "completed",
                "arguments": "{}"
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "created_at": 1796708018,
                "metadata": {},
                "model": "gemini-4-neon",
                "object": "response",
                "output": [],
                "status": "completed",
                "text": {},
                "usage": {
                    "input_tokens": 100,
                    "input_tokens_details": { "cached_tokens": 0 },
                    "output_tokens": 10,
                    "output_tokens_details": { "reasoning_tokens": 4 },
                    "total_tokens": 110
                }
            }
        }),
    ];

    for mut raw in raw_events {
        crate::model::openai::convert::patch(&mut raw);
        let event: ResponseStreamEvent = serde_json::from_value(raw.clone())
            .unwrap_or_else(|e| panic!("failed to deserialize patched event {raw}: {e}"));
        let _ = OpenAIModel::signal(event).unwrap();
    }
}

#[test]
fn patch_fills_missing_created_at_and_usage_details_for_gateway_events() {
    let raw_events = vec![
        json!({
            "type": "response.created",
            "sequence_number": 0,
            "response": {
                "id": "resp_ad2b0d50f966",
                "model": "gpt-6.2-sol",
                "object": "response",
                "output": [],
                "status": "in_progress"
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_ad2b0d50f966",
                "model": "gpt-6.2-sol",
                "object": "response",
                "output": [
                    {
                        "id": "msg_1",
                        "type": "message",
                        "role": "assistant",
                        "status": "completed",
                        "content": [
                            { "type": "output_text", "text": "Hi!" }
                        ]
                    }
                ],
                "status": "completed",
                "usage": {
                    "input_tokens": 27,
                    "input_tokens_details": { "cached_tokens": 0 },
                    "output_tokens": 11,
                    "total_tokens": 38
                }
            }
        }),
    ];

    for mut raw in raw_events {
        crate::model::openai::convert::patch(&mut raw);
        let event: ResponseStreamEvent = serde_json::from_value(raw.clone())
            .unwrap_or_else(|e| panic!("failed to deserialize patched event {raw}: {e}"));
        let _ = OpenAIModel::signal(event).unwrap();
    }
}

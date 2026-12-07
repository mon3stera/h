//! Native and model-based context compaction tests.

use super::super::compact::COMPACT_PROMPT;
use super::*;
use async_openai::error::{ApiError, ApiErrorResponse};
use tokio::net::TcpListener;

#[test]
fn compact_requests_use_input_messages_instead_of_instructions() {
    let request = CompactRequest {
        model: "gpt-5.6-sol".to_owned(),
        input: vec![json!({"role": "user", "content": "old prompt"})],
    };
    let value = serde_json::to_value(request).unwrap();

    assert_eq!(value["model"], "gpt-5.6-sol");
    assert_eq!(value["input"][0]["role"], "user");
    assert!(value.get("instructions").is_none());
}

#[test]
fn model_not_found_disables_native_compaction() {
    let error = OpenAIError::ApiError(ApiErrorResponse {
        status_code: reqwest::StatusCode::SERVICE_UNAVAILABLE,
        api_error: ApiError {
            message: "the compact route has no channel".to_owned(),
            r#type: Some("new_api_error".to_owned()),
            param: None,
            code: Some("model_not_found".to_owned()),
        },
    });

    assert!(is_unsupported_compact_error(&error));
}

#[test]
fn summary_requests_use_a_system_message_without_tools() {
    let provider = provider(ReasoningEffort::High);
    let input = OpenAIProvider::input(&[Message::User("old prompt".into())]).unwrap();
    let request = provider.build_summary_request(input).unwrap();
    let value = serde_json::to_value(request).unwrap();

    assert_eq!(value["model"], "gpt-5.6-sol");
    assert_eq!(value["stream"], false);
    assert_eq!(value["input"][0]["role"], "system");
    assert_eq!(value["input"][0]["content"], COMPACT_PROMPT);
    assert_eq!(value["input"][1]["role"], "user");
    assert!(value.get("tools").is_none());
    assert!(value.get("instructions").is_none());
}

#[test]
fn summary_requests_run_on_the_configured_compact_model() {
    let provider = OpenAIProvider::from_config(
        OpenAIProviderConfig::new(
            "https://example.com",
            "secret",
            "gpt-5.6-sol",
            ReasoningEffort::High,
        )
        .with_compact_model("gpt-4.1-mini"),
    );
    let input = OpenAIProvider::input(&[Message::User("old prompt".into())]).unwrap();
    let request = provider.build_summary_request(input).unwrap();
    let value = serde_json::to_value(request).unwrap();

    assert_eq!(value["model"], "gpt-4.1-mini");
}

#[tokio::test]
async fn unsupported_native_compaction_falls_back_to_a_normal_response() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let mut requests = Vec::new();

        for index in 0..5 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request(&mut stream).await;
            requests.push(request);

            if index < 4 {
                respond(
                    &mut stream,
                    "503 Service Unavailable",
                    json!({
                        "error": {
                            "message": "the compact route has no channel",
                            "type": "new_api_error",
                            "param": null,
                            "code": "model_not_found"
                        }
                    }),
                )
                .await;
            } else {
                respond(
                    &mut stream,
                    "200 OK",
                    json!({
                        "output": [{
                            "type": "message",
                            "id": "msg-1",
                            "status": "completed",
                            "role": "assistant",
                            "content": [{
                                "type": "output_text",
                                "text": "Current task: inspect the project.",
                                "annotations": []
                            }]
                        }]
                    }),
                )
                .await;
            }
        }

        requests
    });

    let provider = OpenAIProvider::from_config(OpenAIProviderConfig::new(
        format!("http://{address}"),
        "secret",
        "gpt-5.6-sol",
        ReasoningEffort::High,
    ));

    let compaction = provider
        .compact(&[Message::User("inspect the project".into())])
        .await
        .unwrap()
        .unwrap();
    let requests = server.await.unwrap();
    let state = serde_json::from_slice::<Vec<Value>>(compaction.state()).unwrap();

    assert!(
        requests[..4]
            .iter()
            .all(|request| request.0 == "/responses/compact")
    );
    assert_eq!(requests[4].0, "/responses");
    assert_eq!(requests[4].1["input"][0]["role"], "system");
    assert_eq!(requests[4].1["input"][1]["role"], "user");
    assert_eq!(*provider.compact_mode.lock(), CompactMode::Model);
    assert_eq!(state.len(), 1);
    assert_eq!(state[0]["role"], "user");
    assert_eq!(
        state[0]["content"],
        "<context_summary>\nCurrent task: inspect the project.\n</context_summary>\n\nContinue the pending task using the context above."
    );
    assert!(compaction.total_tokens().is_some_and(|tokens| tokens > 0));
}

#[tokio::test]
async fn native_compaction_reports_a_local_token_estimate() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_request(&mut stream).await;

        respond(
            &mut stream,
            "200 OK",
            json!({
                "output": [{
                    "type": "compaction",
                    "id": "cmp-1",
                    "encrypted_content": "opaque"
                }]
            }),
        )
        .await;

        request
    });

    let provider = OpenAIProvider::from_config(OpenAIProviderConfig::new(
        format!("http://{address}"),
        "secret",
        "gpt-5.6-sol",
        ReasoningEffort::High,
    ));

    let compaction = provider
        .compact(&[Message::User("inspect the project".into())])
        .await
        .unwrap()
        .unwrap();

    let request = server.await.unwrap();

    assert_eq!(request.0, "/responses/compact");
    assert!(compaction.total_tokens().is_some_and(|tokens| tokens > 0));
}

#[tokio::test]
async fn native_compaction_runs_on_the_configured_compact_model() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_request(&mut stream).await;

        respond(
            &mut stream,
            "200 OK",
            json!({
                "output": [{
                    "type": "compaction",
                    "id": "cmp-1",
                    "encrypted_content": "opaque"
                }]
            }),
        )
        .await;

        request
    });

    let provider = OpenAIProvider::from_config(
        OpenAIProviderConfig::new(
            format!("http://{address}"),
            "secret",
            "gpt-5.6-sol",
            ReasoningEffort::High,
        )
        .with_compact_model("gpt-4.1-mini"),
    );

    provider
        .compact(&[Message::User("inspect the project".into())])
        .await
        .unwrap()
        .unwrap();

    let request = server.await.unwrap();

    assert_eq!(request.0, "/responses/compact");
    assert_eq!(request.1["model"], "gpt-4.1-mini");
}

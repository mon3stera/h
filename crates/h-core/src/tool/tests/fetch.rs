//! Tests for the `fetch` tool and its presenter.

use serde_json::json;
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::*;

#[test]
fn fetch_raw_defaults_to_cleaned_markdown() {
    let omitted: FetchToolArgs = serde_json::from_value(json!({
        "url": "https://example.com",
    }))
    .unwrap();
    let null: FetchToolArgs = serde_json::from_value(json!({
        "url": "https://example.com",
        "raw": null,
    }))
    .unwrap();
    let explicit: FetchToolArgs = serde_json::from_value(json!({
        "url": "https://example.com",
        "raw": true,
    }))
    .unwrap();

    assert!(!omitted.raw());
    assert!(!null.raw());
    assert!(explicit.raw());
}

#[tokio::test]
async fn fetch_saves_full_raw_output_when_the_preview_is_truncated() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let body = (1..=1200)
        .map(|line| format!("fetch line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let response_body = body.clone();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = vec![0; 4_096];
        let _ = stream.read(&mut request).await.unwrap();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    });

    let tool = FetchTool::new().unwrap();
    let output = TypedTool::call(
        &tool,
        FetchToolArgs {
            url: format!("http://{address}"),
            raw: Some(true),
        },
    )
    .await
    .unwrap();
    server.await.unwrap();

    let output_path = output
        .value()
        .result
        .lines()
        .find_map(|line| line.strip_prefix("Full output: "))
        .unwrap();
    let full_output = fs::read_to_string(output_path).await.unwrap();

    assert_eq!(full_output, body);
    assert!(output.value().result.contains("fetch line 1\n"));
    assert!(output.value().result.contains("fetch line 1200"));
    assert!(output.value().result.contains("bytes omitted"));

    let compact = TypedTool::compact(&tool, output.summary().unwrap())
        .unwrap()
        .unwrap();

    assert!(compact.contains("Fetched 1200 lines"));
    assert!(compact.contains(output_path));

    fs::remove_file(output_path).await.unwrap();
}

#[test]
fn fetch_presenter_presents_successful_status() {
    let call = call(
        "fetch",
        json!({ "url": "https://example.com", "raw": false }),
    );
    let result = ToolCallResult {
        id: call.id.clone(),
        outcome: ToolCallOutcome::Success(json!({ "result": "Example" })),
        summary: None,
        images: Vec::new(),
    };
    let presentation = FetchPresenter.completed(&call, &result);

    assert!(matches!(presentation.status, ToolCallStatus::Succeeded));
    assert_eq!(presentation.name, "Fetch");
    assert_eq!(presentation.label, "built-in");
    assert_eq!(presentation.target.as_deref(), Some("https://example.com"));
    assert!(matches!(
        &presentation.blocks[0],
        DisplayBlock::Summary(summary) if summary == "200 OK"
    ));
}

#[test]
fn fetch_presenter_uses_failure_message_as_summary() {
    let call = call(
        "fetch",
        json!({ "url": "https://example.com/missing", "raw": false }),
    );
    let result = ToolCallResult {
        id: call.id.clone(),
        outcome: ToolCallOutcome::Failure {
            message: "404 Not Found".to_owned(),
        },
        summary: None,
        images: Vec::new(),
    };
    let presentation = FetchPresenter.completed(&call, &result);

    assert!(matches!(
        presentation.status,
        ToolCallStatus::Failed { ref message } if message == "404 Not Found"
    ));
    assert!(matches!(
        &presentation.blocks[0],
        DisplayBlock::Summary(summary) if summary == "404 Not Found"
    ));
}

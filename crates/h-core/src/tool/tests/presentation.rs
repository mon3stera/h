//! Tests for the default presenter: naming, redaction and truncation.

use serde_json::json;

use super::*;

#[test]
fn humanizes_tool_names() {
    assert_eq!(humanize_tool_name("read_file"), "Read File");
    assert_eq!(humanize_tool_name("web-search"), "Web Search");
    assert_eq!(humanize_tool_name("GitHub_API"), "GitHub API");
    assert_eq!(humanize_tool_name("___"), "Tool");
}

#[test]
fn running_presents_sorted_redacted_arguments() {
    let presentation = DefaultPresenter.running(&call(
        "custom_tool",
        json!({
            "zeta": 42,
            "api_key": "secret-value",
            "alpha": true,
        }),
    ));

    assert!(matches!(presentation.status, ToolCallStatus::Running));
    assert_eq!(presentation.name, "Custom Tool");
    assert_eq!(presentation.label, "tool");
    assert!(presentation.target.is_none());
    assert!(presentation.blocks.is_empty());

    let DisplayBlock::KeyValue { entries } = &presentation.detail_blocks[0] else {
        panic!("expected key-value arguments in detail_blocks");
    };
    assert_eq!(entries[0].key, "alpha");
    assert_eq!(entries[1].key, "api_key");
    assert_eq!(entries[1].value, REDACTED);
    assert_eq!(entries[2].key, "zeta");
}

#[test]
fn running_presents_non_object_arguments_as_text() {
    for arguments in [json!("hello"), json!([1, 2, 3]), json!(true)] {
        let presentation = DefaultPresenter.running(&call("tool", arguments));
        assert!(presentation.blocks.is_empty());
        assert!(matches!(
            presentation.detail_blocks[0],
            DisplayBlock::TextOutput { .. }
        ));
    }
}

#[test]
fn completed_presents_successful_object_output() {
    let call = call("lookup", json!({}));
    let result = ToolCallResult {
        id: call.id.clone(),
        outcome: ToolCallOutcome::Success(json!({
            "status": "ok",
            "token": "must-not-leak",
        })),
        summary: None,
        images: Vec::new(),
    };
    let presentation = DefaultPresenter.completed(&call, &result);

    assert!(matches!(presentation.status, ToolCallStatus::Succeeded));
    assert!(matches!(
        &presentation.blocks[..],
        [DisplayBlock::Summary(summary)] if summary == "Completed"
    ));
    let DisplayBlock::KeyValue { entries } = &presentation.detail_blocks[0] else {
        panic!("expected key-value output in detail_blocks");
    };
    assert_eq!(entries[0].key, "status");
    assert_eq!(entries[1].key, "token");
    assert_eq!(entries[1].value, REDACTED);
}

#[test]
fn recursively_redacts_nested_sensitive_fields() {
    let presentation = DefaultPresenter.running(&call(
        "nested",
        json!({
            "config": {
                "authorization": "Bearer secret",
                "nested": [{ "password": "secret" }],
            }
        }),
    ));

    let DisplayBlock::KeyValue { entries } = &presentation.detail_blocks[0] else {
        panic!("expected key-value arguments in detail_blocks");
    };
    assert!(entries[0].value.contains(REDACTED));
    assert!(!entries[0].value.contains("Bearer secret"));
    assert!(!entries[0].value.contains("\"secret\""));
}

#[test]
fn completed_presents_failure_with_truncated_message() {
    let call = call("failing_tool", json!({}));
    let result = ToolCallResult {
        id: call.id.clone(),
        outcome: ToolCallOutcome::Failure {
            message: "错误".repeat(MAX_ERROR_CHARS),
        },
        summary: None,
        images: Vec::new(),
    };
    let presentation = DefaultPresenter.completed(&call, &result);

    let ToolCallStatus::Failed { message } = presentation.status else {
        panic!("expected failed status");
    };
    assert!(message.ends_with("… [truncated]"));
    assert!(matches!(presentation.blocks[0], DisplayBlock::Summary(_)));
}

#[test]
fn truncates_long_multiline_unicode_output_safely() {
    let content = (0..30)
        .map(|index| format!("第 {index} 行 {}", "界".repeat(300)))
        .collect::<Vec<_>>()
        .join("\n");
    let call = call("long_output", json!({}));
    let result = ToolCallResult {
        id: call.id.clone(),
        outcome: ToolCallOutcome::Success(Value::String(content)),
        summary: None,
        images: Vec::new(),
    };
    let presentation = DefaultPresenter.completed(&call, &result);

    let DisplayBlock::TextOutput {
        content,
        truncated_lines,
    } = &presentation.detail_blocks[0]
    else {
        panic!("expected text output in detail_blocks");
    };
    assert!(content.ends_with("… [truncated]"));
    assert!(*truncated_lines > 0);
    assert!(content.is_char_boundary(content.len()));
}

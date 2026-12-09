//! Tests for the `grep` tool and its presenter.

use serde_json::json;
use tokio::fs;

use super::*;

#[test]
fn grep_context_defaults_to_zero() {
    let omitted: GrepToolArgs = serde_json::from_value(json!({
        "path": "src",
        "pattern": "main",
    }))
    .unwrap();
    let null: GrepToolArgs = serde_json::from_value(json!({
        "path": "src",
        "pattern": "main",
        "before": null,
        "after": null,
    }))
    .unwrap();
    let explicit: GrepToolArgs = serde_json::from_value(json!({
        "path": "src",
        "pattern": "main",
        "before": 2,
        "after": 3,
    }))
    .unwrap();

    assert_eq!(omitted.before(), 0);
    assert_eq!(omitted.after(), 0);
    assert_eq!(null.before(), 0);
    assert_eq!(null.after(), 0);
    assert_eq!(explicit.before(), 2);
    assert_eq!(explicit.after(), 3);
}

#[tokio::test]
async fn grep_groups_lines_under_a_single_file_heading() {
    let path = temporary_file("grep-grouped");
    fs::write(&path, "before\nneedle\nafter\n").await.unwrap();
    let tool = GrepTool;

    let output = TypedTool::call(
        &tool,
        GrepToolArgs {
            path: path.to_string_lossy().into_owned(),
            pattern: "needle".to_owned(),
            before: Some(1),
            after: Some(1),
        },
    )
    .await
    .unwrap();

    assert_eq!(
        output.value().results,
        format!("{}\n1-before\n2:needle\n3-after\n", path.display())
    );

    fs::remove_file(path).await.unwrap();
}

#[tokio::test]
async fn grep_saves_full_results_and_summarizes_before_truncation() {
    let path = temporary_file("grep-output");
    let content = (1..=600)
        .map(|line| format!("needle {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, content).await.unwrap();
    let tool = GrepTool;

    let output = TypedTool::call(
        &tool,
        GrepToolArgs {
            path: path.to_string_lossy().into_owned(),
            pattern: "needle".to_owned(),
            before: None,
            after: None,
        },
    )
    .await
    .unwrap();
    let output_path = output
        .value()
        .results
        .lines()
        .find_map(|line| line.strip_prefix("Full output: "))
        .unwrap();
    let full_output = fs::read_to_string(output_path).await.unwrap();
    let source_path = path.display().to_string();

    assert_eq!(full_output.matches(&source_path).count(), 1);
    assert!(full_output.starts_with(&format!("{source_path}\n1:needle 1\n")));
    assert!(full_output.contains("\n600:needle 600"));
    assert!(output.value().results.contains("\n1:needle 1\n"));
    assert!(output.value().results.contains("\n600:needle 600"));
    assert!(output.value().results.contains("bytes omitted"));

    let compact = TypedTool::compact(&tool, output.summary().unwrap())
        .unwrap()
        .unwrap();

    assert!(compact.contains("Matched 600 lines"));
    assert!(compact.contains(output_path));

    fs::remove_file(output_path).await.unwrap();
    fs::remove_file(path).await.unwrap();
}

#[test]
fn grep_presenter_presents_running_query() {
    let call = call(
        "grep",
        json!({
            "path": "src",
            "pattern": "parse_markdown",
            "before": 1,
            "after": 2,
        }),
    );

    let presentation = GrepPresenter.running(&call);

    assert!(matches!(presentation.status, ToolCallStatus::Running));
    assert_eq!(presentation.name, "Grep");
    assert_eq!(presentation.label, "built-in");
    assert_eq!(presentation.target.as_deref(), Some("src"));
    assert!(presentation.blocks.is_empty());
}

#[test]
fn grep_presenter_hides_successful_output() {
    let call = call(
        "grep",
        json!({
            "path": "src",
            "pattern": "fn main",
            "before": 0,
            "after": 0,
        }),
    );
    let results = "src/main.rs:21:fn main() {}\nsrc/bin.rs:9:fn main() {}\n";
    let result = ToolCallResult {
        id: call.id.clone(),
        outcome: ToolCallOutcome::Success(json!({ "results": results })),
        summary: None,
        images: Vec::new(),
    };

    let presentation = GrepPresenter.completed(&call, &result);

    assert!(matches!(presentation.status, ToolCallStatus::Succeeded));
    assert_eq!(presentation.target.as_deref(), Some("src"));
    assert!(presentation.blocks.is_empty());
}

#[test]
fn grep_presenter_presents_failure() {
    let call = call(
        "grep",
        json!({ "path": "src", "pattern": "[", "before": 0, "after": 0 }),
    );
    let result = ToolCallResult {
        id: call.id.clone(),
        outcome: ToolCallOutcome::Failure {
            message: "unclosed character class".to_owned(),
        },
        summary: None,
        images: Vec::new(),
    };

    let presentation = GrepPresenter.completed(&call, &result);

    assert!(matches!(
        presentation.status,
        ToolCallStatus::Failed { ref message } if message == "unclosed character class"
    ));
    assert!(matches!(
        &presentation.blocks[0],
        DisplayBlock::Summary(summary) if summary == "Grep failed"
    ));
}

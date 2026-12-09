//! Tests for the `write_file` tool and its presenter.

use serde_json::json;
use tokio::fs;

use super::*;

#[tokio::test]
async fn write_file_invalidates_the_shared_read_buffer() {
    let path = temporary_file("write-invalidation");
    fs::write(&path, "old").await.unwrap();
    let buffers = FileBufferStore::default();
    let reader = ReadFileTool::new(buffers.clone());
    let writer = WriteFileTool::new(buffers.clone());

    let before = TypedTool::call(
        &reader,
        ReadFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            start_line: None,
            end_line: None,
            offset: None,
        },
    )
    .await
    .unwrap()
    .into_value();
    assert_eq!(before.content, "old");
    assert_eq!(buffers.files.read().await.len(), 1);

    let written = TypedTool::call(
        &writer,
        WriteFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            content: "new".to_owned(),
            mode: WriteFileMode::Overwrite,
        },
    )
    .await
    .unwrap()
    .into_value();
    assert_eq!(written.start_line, 1);
    assert!(buffers.files.read().await.is_empty());

    let after = TypedTool::call(
        &reader,
        ReadFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            start_line: None,
            end_line: None,
            offset: None,
        },
    )
    .await
    .unwrap()
    .into_value();
    assert_eq!(after.content, "new");

    fs::remove_file(path).await.unwrap();
}

#[tokio::test]
async fn write_file_appends_and_invalidates_the_shared_read_buffer() {
    let path = temporary_file("append-invalidation");
    fs::write(&path, "first\n").await.unwrap();
    let buffers = FileBufferStore::default();
    let reader = ReadFileTool::new(buffers.clone());
    let writer = WriteFileTool::new(buffers.clone());

    TypedTool::call(
        &reader,
        ReadFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            start_line: None,
            end_line: None,
            offset: None,
        },
    )
    .await
    .unwrap()
    .into_value();
    assert_eq!(buffers.files.read().await.len(), 1);

    let appended = TypedTool::call(
        &writer,
        WriteFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            content: "second\n".to_owned(),
            mode: WriteFileMode::Append,
        },
    )
    .await
    .unwrap()
    .into_value();
    assert_eq!(appended.start_line, 2);
    assert!(buffers.files.read().await.is_empty());

    let output = TypedTool::call(
        &reader,
        ReadFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            start_line: None,
            end_line: None,
            offset: None,
        },
    )
    .await
    .unwrap()
    .into_value();
    assert_eq!(output.content, "first\nsecond");

    fs::remove_file(path).await.unwrap();
}

#[tokio::test]
async fn write_file_creates_missing_parent_directories() {
    let base = std::env::temp_dir().join(format!("h-write-nested-{}", uuid::Uuid::new_v4()));
    let writer = WriteFileTool::new(FileBufferStore::default());

    let nested = base.join("a").join("b").join("notes.txt");
    let written = TypedTool::call(
        &writer,
        WriteFileToolArgs {
            path: nested.to_string_lossy().into_owned(),
            content: "hello".to_owned(),
            mode: WriteFileMode::Overwrite,
        },
    )
    .await
    .unwrap()
    .into_value();
    assert_eq!(written.start_line, 1);
    assert_eq!(fs::read_to_string(&nested).await.unwrap(), "hello");

    // Append mode gets the same guard: a missing directory chain is created.
    let append_target = base.join("c").join("log.txt");
    let appended = TypedTool::call(
        &writer,
        WriteFileToolArgs {
            path: append_target.to_string_lossy().into_owned(),
            content: "line\n".to_owned(),
            mode: WriteFileMode::Append,
        },
    )
    .await
    .unwrap()
    .into_value();
    assert_eq!(appended.start_line, 1);
    assert_eq!(fs::read_to_string(&append_target).await.unwrap(), "line\n");

    fs::remove_dir_all(base).await.unwrap();
}

#[test]
fn write_file_mode_defaults_to_overwrite() {
    let arguments: WriteFileToolArgs = serde_json::from_value(json!({
        "path": "example.txt",
        "content": "replacement",
    }))
    .unwrap();

    assert!(matches!(arguments.mode, WriteFileMode::Overwrite));
}

#[test]
fn write_file_presenter_renders_added_lines_at_absolute_positions() {
    let content = (1..=12)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let call = call(
        "write_file",
        json!({
            "path": "example.txt",
            "content": content,
            "mode": "append",
        }),
    );
    let result = ToolCallResult {
        id: call.id.clone(),
        outcome: ToolCallOutcome::Success(json!({
            "status": "Ok",
            "start_line": 41,
        })),
        summary: None,
        images: Vec::new(),
    };
    let presentation = WriteFilePresenter.completed(&call, &result);

    assert!(matches!(
        &presentation.blocks[0],
        DisplayBlock::Summary(summary) if summary == "Appended 12 lines"
    ));

    let lines = diff_of(&presentation);

    assert_eq!(lines.len(), 12);
    assert_eq!(lines.first().unwrap().number, 41);
    assert_eq!(lines.last().unwrap().number, 52);
    assert!(lines.iter().all(|line| line.kind == DiffLineKind::Added));
}

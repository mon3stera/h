//! Tests for the `read_file` tool, its shared file buffer and its presenter.

use serde_json::json;
use tokio::fs;

use super::*;

#[tokio::test]
async fn read_file_defaults_to_a_bounded_first_page() {
    let path = temporary_file("bounded-read");
    let content = (1..=MAX_READ_LINES + 50)
        .map(|_| "x")
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, content).await.unwrap();

    let tool = ReadFileTool::new(FileBufferStore::default());
    let output = TypedTool::call(
        &tool,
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

    assert_eq!(output.start_line, 1);
    assert_eq!(output.end_line, Some(MAX_READ_LINES));
    assert_eq!(output.total_lines, None);
    assert!(output.has_more);
    assert_eq!(output.content.lines().count(), MAX_READ_LINES);
    assert_eq!(output.next_start_line, Some(MAX_READ_LINES + 1));
    assert_eq!(output.next_offset, Some(0));

    fs::remove_file(path).await.unwrap();
}

#[tokio::test]
async fn read_file_uses_one_based_inclusive_ranges() {
    let path = temporary_file("inclusive-read");
    fs::write(&path, "one\ntwo\n\nfour\nfive\n").await.unwrap();

    let tool = ReadFileTool::new(FileBufferStore::default());
    let output = TypedTool::call(
        &tool,
        ReadFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            start_line: Some(2),
            end_line: Some(4),
            offset: None,
        },
    )
    .await
    .unwrap()
    .into_value();

    assert_eq!(output.content, "two\n\nfour");
    assert_eq!(output.start_line, 2);
    assert_eq!(output.end_line, Some(4));
    assert_eq!(output.total_lines, None);
    assert!(output.has_more);

    fs::remove_file(path).await.unwrap();
}

#[tokio::test]
async fn read_file_validates_ranges_before_reading() {
    let tool = ReadFileTool::new(FileBufferStore::default());
    let missing = temporary_file("missing").to_string_lossy().into_owned();

    for (start_line, end_line, expected) in [
        (Some(0), None, "start_line must be at least 1"),
        (
            Some(5),
            Some(4),
            "end_line must be greater than or equal to start_line",
        ),
    ] {
        let error = TypedTool::call(
            &tool,
            ReadFileToolArgs {
                path: missing.clone(),
                start_line,
                end_line,
                offset: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), expected);
    }
}

#[tokio::test]
async fn read_file_clamps_explicit_ranges_to_the_page_limit() {
    let path = temporary_file("clamped-read");
    let content = (1..=MAX_READ_LINES + 100)
        .map(|_| "x")
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, content).await.unwrap();

    let tool = ReadFileTool::new(FileBufferStore::default());
    let output = TypedTool::call(
        &tool,
        ReadFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            start_line: Some(2),
            end_line: Some(MAX_READ_LINES + 100),
            offset: None,
        },
    )
    .await
    .unwrap()
    .into_value();

    assert_eq!(output.start_line, 2);
    assert_eq!(output.end_line, Some(MAX_READ_LINES + 1));
    assert_eq!(output.content.lines().count(), MAX_READ_LINES);
    assert!(output.has_more);

    fs::remove_file(path).await.unwrap();
}

#[test]
fn read_file_description_explains_the_clamp() {
    let tool = ReadFileTool::new(FileBufferStore::default());

    assert!(TypedTool::description(&tool).contains("500 lines and 16384 characters"));
}

#[tokio::test]
async fn read_file_continues_a_long_unicode_line_by_byte_offset() {
    let path = temporary_file("character-page");
    let content = "界".repeat(MAX_READ_CHARS + 10);
    fs::write(&path, &content).await.unwrap();
    let tool = ReadFileTool::new(FileBufferStore::default());

    let first = TypedTool::call(
        &tool,
        ReadFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            start_line: Some(1),
            end_line: Some(1),
            offset: None,
        },
    )
    .await
    .unwrap()
    .into_value();
    assert_eq!(first.content.chars().count(), MAX_READ_CHARS);
    assert_eq!(first.next_start_line, Some(1));
    assert_eq!(first.next_offset, Some(MAX_READ_CHARS * "界".len()));
    assert_eq!(first.truncated_bytes, 10 * "界".len());

    let second = TypedTool::call(
        &tool,
        ReadFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            start_line: first.next_start_line,
            end_line: Some(1),
            offset: first.next_offset,
        },
    )
    .await
    .unwrap()
    .into_value();
    assert_eq!(second.content, "界".repeat(10));
    assert!(!second.has_more);

    fs::remove_file(path).await.unwrap();
}

#[tokio::test]
async fn read_file_continues_after_a_multiline_character_page() {
    let path = temporary_file("multiline-character-page");
    let (first_line, second_line, third_line) =
        ("a".repeat(1_000), "界".repeat(MAX_READ_CHARS), "tail");
    let content = format!("{first_line}\n{second_line}\n{third_line}");
    fs::write(&path, content).await.unwrap();
    let tool = ReadFileTool::new(FileBufferStore::default());

    let first = TypedTool::call(
        &tool,
        ReadFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            start_line: Some(1),
            end_line: Some(3),
            offset: None,
        },
    )
    .await
    .unwrap()
    .into_value();
    let continued_chars = MAX_READ_CHARS - first_line.len() - 1;
    let continued_bytes = continued_chars * "界".len();
    let remaining_second_line = second_line.chars().count() - continued_chars;
    let remaining_bytes = remaining_second_line * "界".len() + 1 + third_line.len();

    assert_eq!(first.content.chars().count(), MAX_READ_CHARS);
    assert_eq!(first.end_line, Some(2));
    assert_eq!(first.next_start_line, Some(2));
    assert_eq!(first.next_offset, Some(continued_bytes));
    assert_eq!(first.truncated_lines, 2);
    assert_eq!(first.truncated_bytes, remaining_bytes);

    let second = TypedTool::call(
        &tool,
        ReadFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            start_line: first.next_start_line,
            end_line: Some(3),
            offset: first.next_offset,
        },
    )
    .await
    .unwrap()
    .into_value();

    assert_eq!(
        second.content,
        format!("{}\n{third_line}", "界".repeat(remaining_second_line))
    );
    assert_eq!(second.start_line, 2);
    assert_eq!(second.end_line, Some(3));
    assert!(!second.has_more);
    assert_eq!(second.next_start_line, None);
    assert_eq!(second.next_offset, None);

    fs::remove_file(path).await.unwrap();
}

#[tokio::test]
async fn read_file_handles_empty_and_past_eof_ranges() {
    let path = temporary_file("empty-read");
    fs::write(&path, "").await.unwrap();

    let tool = ReadFileTool::new(FileBufferStore::default());
    let output = TypedTool::call(
        &tool,
        ReadFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            start_line: Some(10),
            end_line: None,
            offset: None,
        },
    )
    .await
    .unwrap()
    .into_value();

    assert!(output.content.is_empty());
    assert_eq!(output.start_line, 10);
    assert_eq!(output.end_line, None);
    assert_eq!(output.total_lines, Some(0));
    assert!(!output.has_more);

    fs::remove_file(path).await.unwrap();
}

#[tokio::test]
async fn file_indexes_extend_lazily_and_refresh_external_changes() {
    let path = temporary_file("index-refresh");
    let content = (1..=MAX_READ_LINES + 50)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, content).await.unwrap();
    let buffers = FileBufferStore::default();
    let reader = ReadFileTool::new(buffers.clone());

    let first = TypedTool::call(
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
    assert_eq!(first.total_lines, None);

    let index = buffers.files.read().await.values().next().cloned().unwrap();
    let indexed = index.lock().await;
    assert_eq!(indexed.line_starts.len(), MAX_READ_LINES + 1);
    assert!(indexed.scanned_to < fs::metadata(&path).await.unwrap().len());
    drop(indexed);

    fs::write(&path, "new content").await.unwrap();
    let refreshed = TypedTool::call(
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
    assert_eq!(refreshed.content, "new content");
    assert_eq!(refreshed.total_lines, Some(1));

    fs::remove_file(path).await.unwrap();
}

#[tokio::test]
async fn read_file_reaches_eof_and_remembers_exact_total() {
    let path = temporary_file("known-total");
    fs::write(&path, "one\ntwo\nthree").await.unwrap();
    let buffers = FileBufferStore::default();
    let reader = ReadFileTool::new(buffers.clone());

    let output = TypedTool::call(
        &reader,
        ReadFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            start_line: Some(2),
            end_line: Some(3),
            offset: None,
        },
    )
    .await
    .unwrap()
    .into_value();
    assert_eq!(output.content, "two\nthree");
    assert_eq!(output.total_lines, Some(3));
    assert!(!output.has_more);

    let index = buffers.files.read().await.values().next().cloned().unwrap();
    assert_eq!(index.lock().await.total_lines, Some(3));

    fs::remove_file(path).await.unwrap();
}

#[tokio::test]
async fn read_file_normalizes_crlf_and_preserves_blank_lines() {
    let path = temporary_file("line-semantics");
    fs::write(&path, b"one\r\n\r\nthree\r\n").await.unwrap();
    let reader = ReadFileTool::new(FileBufferStore::default());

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
    assert_eq!(output.content, "one\n\nthree");
    assert_eq!(output.total_lines, Some(3));

    fs::remove_file(path).await.unwrap();
}

#[tokio::test]
async fn read_file_rejects_invalid_utf8_in_scanned_lines() {
    let path = temporary_file("invalid-utf8");
    fs::write(&path, [0xff, b'\n']).await.unwrap();
    let reader = ReadFileTool::new(FileBufferStore::default());

    let error = TypedTool::call(
        &reader,
        ReadFileToolArgs {
            path: path.to_string_lossy().into_owned(),
            start_line: None,
            end_line: None,
            offset: None,
        },
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("invalid utf-8"));

    fs::remove_file(path).await.unwrap();
}

#[tokio::test]
async fn read_file_reads_supported_images_and_attaches_image_payload() {
    let path = temporary_file("sample.png");
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png.extend_from_slice(&13_u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&128_u32.to_be_bytes());
    png.extend_from_slice(&96_u32.to_be_bytes());
    fs::write(&path, &png).await.unwrap();

    let reader = ReadFileTool::new(FileBufferStore::default());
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
    .unwrap();

    assert_eq!(output.images().len(), 1);
    assert_eq!(output.images()[0].media_type(), "image/png");
    assert_eq!((output.images()[0].width(), output.images()[0].height()), (128, 96));

    let compacted = TypedTool::compact(&reader, output.summary().unwrap())
        .unwrap()
        .unwrap();
    assert!(compacted.contains("image/png 128x96"));

    let call = ToolCall::new(
        "call-img",
        "read_file",
        json!({ "path": path.to_string_lossy() }),
    );
    let result = ToolCallResult::success_with_summary(
        call.id().clone(),
        serde_json::to_value(output.value()).unwrap(),
        output.summary().cloned(),
    )
    .with_images(output.images().to_vec());
    let presentation = ReadFilePresenter.completed(&call, &result);
    assert!(presentation.blocks.is_empty());
    assert!(matches!(
        presentation.detail_blocks.as_slice(),
        [DisplayBlock::Summary(summary)] if summary.contains("Image: image/png 128x96")
    ));

    fs::remove_file(path).await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn proc_files_bypass_the_reusable_index() {
    let buffers = FileBufferStore::default();
    let reader = ReadFileTool::new(buffers.clone());

    let first = TypedTool::call(
        &reader,
        ReadFileToolArgs {
            path: "/proc/uptime".to_owned(),
            start_line: None,
            end_line: None,
            offset: None,
        },
    )
    .await
    .unwrap()
    .into_value();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let second = TypedTool::call(
        &reader,
        ReadFileToolArgs {
            path: "/proc/uptime".to_owned(),
            start_line: None,
            end_line: None,
            offset: None,
        },
    )
    .await
    .unwrap()
    .into_value();

    assert_ne!(first.content, second.content);
    assert!(buffers.files.read().await.is_empty());
}

#[test]
fn read_file_presenter_hides_successful_output() {
    let call = call("read_file", json!({ "path": "src/main.rs" }));
    let result = ToolCallResult {
        id: call.id.clone(),
        outcome: ToolCallOutcome::Success(json!({
            "content": "fn two() {}\nfn three() {}",
            "start_line": 2,
            "end_line": 3,
            "total_lines": 10,
            "has_more": true,
        })),
        summary: None,
        images: Vec::new(),
    };
    let presentation = ReadFilePresenter.completed(&call, &result);

    assert!(matches!(presentation.status, ToolCallStatus::Succeeded));
    assert_eq!(presentation.name, "ReadFile");
    assert_eq!(presentation.label, "built-in");
    assert_eq!(presentation.target.as_deref(), Some("src/main.rs"));
    assert!(presentation.blocks.is_empty());
    assert!(matches!(
        &presentation.detail_blocks[..],
        [
            DisplayBlock::Summary(summary),
            DisplayBlock::CodeBlock {
                content,
                show_line_numbers: true,
                start_line_number: 2,
                ..
            },
        ] if summary == "Lines 2-3"
            && content == "fn two() {}\nfn three() {}"
    ));
}

#[test]
fn read_file_presenter_hides_running_output() {
    let call = call("read_file", json!({ "path": "src/main.rs" }));

    let presentation = ReadFilePresenter.running(&call);

    assert!(matches!(presentation.status, ToolCallStatus::Running));
    assert_eq!(presentation.target.as_deref(), Some("src/main.rs"));
    assert!(presentation.blocks.is_empty());
}

#[test]
fn read_file_presenter_presents_failure() {
    let call = call("read_file", json!({ "path": "missing.rs" }));
    let result = ToolCallResult {
        id: call.id.clone(),
        outcome: ToolCallOutcome::Failure {
            message: "not found".to_owned(),
        },
        summary: None,
        images: Vec::new(),
    };
    let presentation = ReadFilePresenter.completed(&call, &result);

    assert!(matches!(
        presentation.status,
        ToolCallStatus::Failed { ref message } if message == "not found"
    ));
    assert!(matches!(
        &presentation.blocks[0],
        DisplayBlock::Summary(summary) if summary == "Failed to read file"
    ));
}

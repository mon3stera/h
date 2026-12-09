//! Tests for bash argument parsing and the bash presenter.

use serde_json::json;

use super::*;

#[test]
fn bash_arguments_deserialize_by_action() {
    let run_blocking: BashToolArgs = serde_json::from_value(json!({
        "action": "run_blocking",
        "command": "cargo test"
    }))
    .unwrap();
    assert!(matches!(
        run_blocking,
        BashToolArgs::RunBlocking {
            command,
            brief: None,
        } if command == "cargo test"
    ));

    let run_background: BashToolArgs = serde_json::from_value(json!({
        "action": "run_background",
        "command": "cargo watch"
    }))
    .unwrap();
    assert!(matches!(
        run_background,
        BashToolArgs::RunBackground {
            command,
            session_id: None,
        } if command == "cargo watch"
    ));

    let send: BashToolArgs = serde_json::from_value(json!({
        "action": "send",
        "command": null,
        "session_id": "session-1",
        "input": "yes\n"
    }))
    .unwrap();
    assert!(matches!(
        send,
        BashToolArgs::Send { session_id, input }
            if session_id == "session-1" && input == "yes\n"
    ));
}

#[test]
fn bash_arguments_reject_missing_action_specific_fields() {
    for arguments in [
        json!({"action": "run_blocking"}),
        json!({"action": "send", "session_id": "session-1"}),
        json!({"action": "wait"}),
    ] {
        assert!(serde_json::from_value::<BashToolArgs>(arguments).is_err());
    }
}

#[test]
fn bash_presenter_presents_running_command() {
    let call = call(
        "bash",
        json!({
            "action": "run_blocking",
            "command": "printf 'one\ntwo'",
        }),
    );

    let presentation = BashPresenter.running(&call);

    assert!(matches!(presentation.status, ToolCallStatus::Running));
    assert_eq!(presentation.name, "Bash");
    assert_eq!(presentation.label, "built-in");
    assert_eq!(presentation.target.as_deref(), Some("printf 'one\\ntwo'"));
    assert!(presentation.blocks.is_empty());
}

#[test]
fn bash_presenter_renders_combined_blocking_output() {
    let call = call(
        "bash",
        json!({
            "action": "run_blocking",
            "command": "cargo test",
        }),
    );
    let result = ToolCallResult::success(
        call.id.clone(),
        serde_json::to_value(BashToolOutput::RanBlocking {
            output: "building\r\u{1b}[32mok\u{1b}[0m\u{1b}[K\nwarning\n".to_owned(),
            exit_code: Some(0),
            signal: None,
        })
        .unwrap(),
    );

    let presentation = BashPresenter.completed(&call, &result);

    assert!(matches!(presentation.status, ToolCallStatus::Succeeded));
    assert!(matches!(
        &presentation.blocks[..],
        [DisplayBlock::Summary(summary)] if summary == "Command completed"
    ));
    assert!(matches!(
        &presentation.detail_blocks[..],
        [DisplayBlock::CodeBlock {
            language: Some(language),
            content: output,
            truncated_lines: 2,
            show_line_numbers: false,
            start_line_number: 1,
        }] if language == "console" && output == "ok\nwarning"
    ));
}

#[test]
fn bash_presenter_keeps_twenty_head_and_tail_lines_in_verbose_output() {
    let call = call(
        "bash",
        json!({
            "action": "run_blocking",
            "command": "printf output",
        }),
    );
    let output = (1..=45)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let result = ToolCallResult::success(
        call.id.clone(),
        serde_json::to_value(BashToolOutput::RanBlocking {
            output,
            exit_code: Some(0),
            signal: None,
        })
        .unwrap(),
    );

    let presentation = BashPresenter.completed(&call, &result);

    assert!(matches!(
        &presentation.detail_blocks[0],
        DisplayBlock::CodeBlock {
            content,
            truncated_lines: 41,
            ..
        } if content.starts_with("line 1\nline 2\n")
            && content.contains("\n... +5 lines\n")
            && content.ends_with("\nline 44\nline 45")
    ));
}

#[test]
fn bash_presenter_keeps_short_output_without_an_omission_marker() {
    let call = call(
        "bash",
        json!({
            "action": "run_blocking",
            "command": "printf output",
        }),
    );
    let result = ToolCallResult::success(
        call.id.clone(),
        serde_json::to_value(BashToolOutput::RanBlocking {
            output: "one\ntwo\nthree\nfour\n".to_owned(),
            exit_code: Some(0),
            signal: None,
        })
        .unwrap(),
    );

    let presentation = BashPresenter.completed(&call, &result);

    assert!(matches!(
        &presentation.detail_blocks[0],
        DisplayBlock::CodeBlock {
            content,
            truncated_lines: 4,
            ..
        } if content == "one\ntwo\nthree\nfour"
    ));
}

#[test]
fn bash_presenter_reports_nonzero_exit_code_in_compact_summary() {
    let call = call(
        "bash",
        json!({
            "action": "run_blocking",
            "command": "false",
        }),
    );
    let result = ToolCallResult::success(
        call.id.clone(),
        serde_json::to_value(BashToolOutput::RanBlocking {
            output: "boom\n".to_owned(),
            exit_code: Some(2),
            signal: None,
        })
        .unwrap(),
    );

    let presentation = BashPresenter.completed(&call, &result);

    assert!(matches!(
        &presentation.blocks[..],
        [DisplayBlock::Summary(summary)] if summary == "Command exited with code 2"
    ));
    assert!(matches!(
        &presentation.detail_blocks[..],
        [DisplayBlock::CodeBlock { content, .. }] if content == "boom"
    ));
}

#[test]
fn bash_presenter_renders_streaming_progress_in_always_visible_blocks() {
    let call = call(
        "bash",
        json!({
            "action": "run_blocking",
            "command": "cargo test",
        }),
    );

    let presentation = BashPresenter.progress(
        &call,
        &ToolProgress::Output {
            content: "line 9\nline 10".to_owned(),
            omitted_lines: 8,
        },
    );

    assert!(matches!(presentation.status, ToolCallStatus::Running));
    assert!(matches!(
        &presentation.blocks[..],
        [DisplayBlock::CodeBlock {
            language: Some(language),
            content,
            truncated_lines: 3,
            show_line_numbers: false,
            start_line_number: 1,
        }] if language == "console" && content == "... +8 lines\nline 9\nline 10"
    ));
}

#[test]
fn bash_presenter_surfaces_a_terminating_signal_without_output() {
    let call = call(
        "bash",
        json!({
            "action": "run_blocking",
            "command": "kill -TERM $$",
        }),
    );
    let result = ToolCallResult::success(
        call.id.clone(),
        serde_json::to_value(BashToolOutput::RanBlocking {
            output: String::new(),
            exit_code: None,
            signal: Some(15),
        })
        .unwrap(),
    );

    let presentation = BashPresenter.completed(&call, &result);

    assert!(matches!(presentation.status, ToolCallStatus::Succeeded));
    assert!(matches!(
        &presentation.blocks[..],
        [
            DisplayBlock::Summary(summary),
            DisplayBlock::KeyValue { entries },
        ] if summary == "Command completed with no output"
            && entries.len() == 1
            && entries[0].key == "signal"
            && entries[0].value == "15"
    ));
}

#[test]
fn bash_presenter_surfaces_background_session_id() {
    let call = call(
        "bash",
        json!({
            "action": "run_background",
            "command": "cargo watch",
        }),
    );
    let result = ToolCallResult::success(
        call.id.clone(),
        serde_json::to_value(BashToolOutput::Spawned {
            session_id: "session-1".to_owned(),
        })
        .unwrap(),
    );

    let presentation = BashPresenter.completed(&call, &result);

    assert!(matches!(presentation.status, ToolCallStatus::Succeeded));
    assert!(matches!(
        &presentation.blocks[..],
        [DisplayBlock::Summary(summary)] if summary == "Started background session"
    ));
    assert!(matches!(
        &presentation.detail_blocks[..],
        [DisplayBlock::KeyValue { entries }]
            if entries.len() == 1
                && entries[0].key == "session_id"
                && entries[0].value == "session-1"
    ));
}

#[test]
fn bash_presenter_does_not_echo_sent_input() {
    let call = call(
        "bash",
        json!({
            "action": "send",
            "session_id": "session-1",
            "input": "super-secret-password\n",
        }),
    );

    let presentation = BashPresenter.running(&call);

    assert_eq!(presentation.target.as_deref(), Some("session-1"));
    assert!(matches!(
        &presentation.blocks[..],
        [DisplayBlock::Summary(summary)] if summary == "Sending input"
    ));
    assert!(!format!("{:?}", presentation.blocks).contains("super-secret-password"));
}

#[test]
fn bash_presenter_marks_session_state_errors_as_failed() {
    let call = call(
        "bash",
        json!({
            "action": "view",
            "session_id": "session-1",
        }),
    );

    for (output, expected) in [
        (
            BashToolOutput::NoBusyCommand,
            "No command is running in this session",
        ),
        (BashToolOutput::SessionBusy, "Session is busy"),
        (BashToolOutput::SessionNotExist, "Session does not exist"),
    ] {
        let result =
            ToolCallResult::success(call.id.clone(), serde_json::to_value(output).unwrap());

        let presentation = BashPresenter.completed(&call, &result);

        assert!(matches!(
            presentation.status,
            ToolCallStatus::Failed { ref message } if message == expected
        ));
        assert!(matches!(
            &presentation.blocks[..],
            [DisplayBlock::Summary(summary)] if summary == expected
        ));
    }
}

#[test]
fn bash_presenter_presents_waited_session_output() {
    let call = call(
        "bash",
        json!({
            "action": "wait",
            "session_id": "session-1",
        }),
    );
    let result = ToolCallResult::success(
        call.id.clone(),
        serde_json::to_value(BashToolOutput::Output {
            output: "\u{1b}[32mdone\u{1b}[0m\r\n".to_owned(),
            path: None,
        })
        .unwrap(),
    );

    let presentation = BashPresenter.completed(&call, &result);

    assert!(matches!(presentation.status, ToolCallStatus::Succeeded));
    assert_eq!(presentation.target.as_deref(), Some("session-1"));
    assert!(matches!(
        &presentation.blocks[..],
        [DisplayBlock::Summary(summary)] if summary == "Session finished"
    ));
    assert!(matches!(
        &presentation.detail_blocks[..],
        [DisplayBlock::CodeBlock {
            content,
            truncated_lines: 1,
            show_line_numbers: false,
            ..
        }] if content == "done"
    ));
}

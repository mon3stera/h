//! Tests for blocking execution, backend selection and the tmux backend.

use std::{env, time::Duration};

use tokio::{fs, time::sleep};
use uuid::Uuid;

use super::tmux::TMUX_POLL_INTERVAL;
use crate::tool::ToolProgress;
use super::*;

fn tmux_tool() -> Option<TmuxBashTool> {
    TmuxBashTool::available()
        .then(|| TmuxBashTool::with_socket(format!("h-bash-test-{}", Uuid::new_v4().simple())))
}

fn spawned(output: BashToolOutput) -> String {
    match output {
        BashToolOutput::Spawned { session_id } => session_id,
        output => panic!("expected a spawned session, got {output:?}"),
    }
}

fn output(output: BashToolOutput) -> String {
    match output {
        BashToolOutput::Output { output, .. } => output,
        output => panic!("expected session output, got {output:?}"),
    }
}

async fn wait_until_done(tool: &TmuxBashTool, session_id: &str) {
    let session = tool.session(session_id).unwrap();

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let session = session.lock().await;
            if tool.command_done(&session).await.unwrap() {
                break;
            }
            drop(session);

            sleep(TMUX_POLL_INTERVAL).await;
        }
    })
    .await
    .expect("the tmux command should finish");
}

fn noop_progress() -> ToolProgressReporter {
    ToolProgressReporter::noop()
}

#[tokio::test]
async fn brief_success_keeps_output_in_file() {
    let result = run_blocking(
        "printf stdout; printf stderr >&2".to_owned(),
        true,
        &noop_progress(),
    )
    .await
    .unwrap();
    let BashToolOutput::Succeeded {
        summary,
        output_path: Some(output_path),
        ..
    } = result
    else {
        panic!("expected a brief success result");
    };

    assert_eq!(
        summary,
        "Command \"printf stdout; printf stderr >&2\" succeeded."
    );
    assert_eq!(
        fs::read_to_string(&output_path).await.unwrap(),
        "stdoutstderr"
    );

    fs::remove_file(output_path).await.unwrap();
}

#[tokio::test]
async fn blocking_preserves_output_order() {
    let command = "printf out1; printf err1 >&2; printf out2; printf err2 >&2";
    let result = run_blocking(command.to_owned(), false, &noop_progress())
        .await
        .unwrap();

    assert!(matches!(
        result,
        BashToolOutput::RanBlocking {
            ref output,
            exit_code: Some(0),
            signal: None,
        } if output == "out1err1out2err2"
    ));
}

#[tokio::test]
async fn brief_does_not_hide_failed_output() {
    let result = run_blocking(
        "printf failure; exit 7".to_owned(),
        true,
        &noop_progress(),
    )
    .await
    .unwrap();

    assert!(matches!(
        result,
        BashToolOutput::RanBlocking {
            ref output,
            exit_code: Some(7),
            ..
        } if output == "failure"
    ));
}

#[tokio::test]
async fn non_brief_success_saves_full_output_when_the_preview_is_truncated() {
    let command = "i=0; while [ \"$i\" -lt 20000 ]; do printf x; i=$((i + 1)); done";
    let result = run_blocking(command.to_owned(), false, &noop_progress())
        .await
        .unwrap();
    let BashToolOutput::RanBlocking {
        output,
        exit_code: Some(0),
        signal: None,
    } = result
    else {
        panic!("expected a successful blocking result");
    };
    let output_path = output
        .lines()
        .find_map(|line| line.strip_prefix("Full output: "))
        .unwrap();

    assert!(output.contains("bytes omitted"));
    assert_eq!(
        fs::read_to_string(output_path).await.unwrap(),
        "x".repeat(20_000)
    );

    fs::remove_file(output_path).await.unwrap();
}

#[tokio::test]
async fn blocking_reports_a_nonzero_exit_code() {
    let result = run_blocking("exit 7".to_owned(), false, &noop_progress())
        .await
        .unwrap();

    assert!(matches!(
        result,
        BashToolOutput::RanBlocking {
            ref output,
            exit_code: Some(7),
            signal: None,
        } if output.is_empty()
    ));
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        serde_json::json!({
            "RanBlocking": {
                "output": "",
                "exit_code": 7,
                "signal": null,
            }
        })
    );
}

#[tokio::test]
async fn blocking_reports_the_terminating_signal() {
    let result = run_blocking("kill -TERM $$".to_owned(), false, &noop_progress())
        .await
        .unwrap();

    assert!(matches!(
        result,
        BashToolOutput::RanBlocking {
            ref output,
            exit_code: None,
            signal: Some(15),
        } if output.is_empty()
    ));
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        serde_json::json!({
            "RanBlocking": {
                "output": "",
                "exit_code": null,
                "signal": 15,
            }
        })
    );
}

#[test]
fn bash_tool_selects_the_available_backend() {
    assert!(matches!(
        BashTool::with_tmux_available(true).backend,
        BashBackend::Tmux(_)
    ));
    assert!(matches!(
        BashTool::with_tmux_available(false).backend,
        BashBackend::Pty(_)
    ));
}

#[tokio::test]
async fn tmux_backend_waits_for_output_and_reuses_a_finished_session() {
    let Some(tool) = tmux_tool() else {
        return;
    };

    let session_id = spawned(
        tool.run_background(None, "printf first".to_owned())
            .await
            .unwrap(),
    );
    let first = output(tool.wait(session_id.clone(), &noop_progress()).await.unwrap());
    assert_eq!(first, "first");

    let reused = spawned(
        tool.run_background(Some(session_id.clone()), "printf second".to_owned())
            .await
            .unwrap(),
    );
    assert_eq!(reused, session_id);

    let second = output(tool.wait(session_id, &noop_progress()).await.unwrap());
    assert_eq!(second, "second");
}

#[tokio::test]
async fn tmux_backend_preserves_shell_state_between_commands() {
    let Some(tool) = tmux_tool() else {
        return;
    };

    // `$PWD` never carries a trailing slash, but `temp_dir()` does on
    // macOS (`$TMPDIR` ends in `/`), so compare against the trimmed form.
    let temp_dir = env::temp_dir();
    let directory = temp_dir.to_str().unwrap().trim_end_matches('/');
    let command = format!(
        "cd {}; export H_TMUX_TEST_STATE=preserved",
        TmuxBashTool::shell_quote(directory)
    );
    let session_id = spawned(tool.run_background(None, command).await.unwrap());
    assert_eq!(
        output(tool.wait(session_id.clone(), &noop_progress()).await.unwrap()),
        ""
    );

    let session_id = spawned(
        tool.run_background(
            Some(session_id),
            "printf '%s:%s' \"$PWD\" \"$H_TMUX_TEST_STATE\"".to_owned(),
        )
        .await
        .unwrap(),
    );
    let state = output(tool.wait(session_id, &noop_progress()).await.unwrap());

    assert_eq!(state, format!("{directory}:preserved"));
}

#[tokio::test]
async fn tmux_backend_keeps_historical_output_in_its_log() {
    let Some(tool) = tmux_tool() else {
        return;
    };

    let session_id = spawned(
        tool.run_background(None, "printf first".to_owned())
            .await
            .unwrap(),
    );
    tool.wait(session_id.clone(), &noop_progress()).await.unwrap();
    let session_id = spawned(
        tool.run_background(Some(session_id), "printf second".to_owned())
            .await
            .unwrap(),
    );
    tool.wait(session_id.clone(), &noop_progress()).await.unwrap();

    let BashToolOutput::FilePath { path } = tool.log_path(session_id).await else {
        panic!("expected a log file path");
    };
    let history = fs::read_to_string(path).await.unwrap();

    assert!(history.contains("first"));
    assert!(history.contains("second"));
}

#[tokio::test]
async fn tmux_backend_notices_completion_without_an_explicit_wait() {
    let Some(tool) = tmux_tool() else {
        return;
    };

    let session_id = spawned(
        tool.run_background(None, "printf first".to_owned())
            .await
            .unwrap(),
    );
    wait_until_done(&tool, &session_id).await;

    let reused = tool
        .run_background(Some(session_id.clone()), "printf second".to_owned())
        .await
        .unwrap();
    assert_eq!(spawned(reused), session_id);
    assert_eq!(
        output(tool.wait(session_id, &noop_progress()).await.unwrap()),
        "second"
    );
}

#[tokio::test]
async fn bash_tool_dispatches_background_calls_to_tmux() {
    let Some(backend) = tmux_tool() else {
        return;
    };
    let tool = BashTool {
        backend: BashBackend::Tmux(backend),
    };

    let session_id = spawned(
        TypedTool::call(
            &tool,
            BashToolArgs::RunBackground {
                command: "printf dispatched".to_owned(),
                session_id: None,
            },
        )
        .await
        .unwrap()
        .into_value(),
    );
    let waited = TypedTool::call(&tool, BashToolArgs::Wait { session_id })
        .await
        .unwrap()
        .into_value();

    assert_eq!(output(waited), "dispatched");
}

#[tokio::test]
async fn tmux_backend_sends_literal_input_to_a_running_command() {
    let Some(tool) = tmux_tool() else {
        return;
    };

    let session_id = spawned(
        tool.run_background(
            None,
            "read value; printf 'received:%s' \"$value\"".to_owned(),
        )
        .await
        .unwrap(),
    );

    tool.send(session_id.clone(), "hello world\n".to_owned())
        .await
        .unwrap();

    let waited = tokio::time::timeout(
        Duration::from_secs(2),
        tool.wait(session_id, &noop_progress()),
    )
    .await
    .expect("the newline should submit the input")
    .unwrap();
    assert!(output(waited).contains("received:hello world"));
}

#[tokio::test]
async fn tmux_backend_terminates_the_session() {
    let Some(tool) = tmux_tool() else {
        return;
    };

    let session_id = spawned(
        tool.run_background(None, "sleep 30".to_owned())
            .await
            .unwrap(),
    );

    assert!(matches!(
        tool.terminate(session_id.clone()).await.unwrap(),
        BashToolOutput::Terminated
    ));
    assert!(matches!(
        tool.view(session_id).await.unwrap(),
        BashToolOutput::NoBusyCommand
    ));
}

#[tokio::test]
async fn tmux_backend_rejects_a_second_command_while_busy() {
    let Some(tool) = tmux_tool() else {
        return;
    };

    let session_id = spawned(
        tool.run_background(None, "sleep 30".to_owned())
            .await
            .unwrap(),
    );
    let second = tool
        .run_background(Some(session_id.clone()), "printf second".to_owned())
        .await
        .unwrap();

    assert!(matches!(second, BashToolOutput::SessionBusy));
    tool.terminate(session_id).await.unwrap();
}

#[tokio::test]
async fn cancelling_a_tmux_wait_terminates_its_session() {
    let Some(tool) = tmux_tool() else {
        return;
    };

    let session_id = spawned(
        tool.run_background(None, "sleep 30".to_owned())
            .await
            .unwrap(),
    );

    tool.cancel(BashToolArgs::Wait {
        session_id: session_id.clone(),
    })
    .await
    .unwrap();

    assert!(matches!(
        tool.view(session_id).await.unwrap(),
        BashToolOutput::NoBusyCommand
    ));
}

#[test]
fn rolling_output_keeps_only_the_fixed_tail_window_and_counts_omitted_lines() {
    let mut rolling = TerminalOutput::new(3);
    assert!(rolling.snapshot(3).is_none());

    rolling.push_bytes(b"\x1b[32mline 1\x1b[0m\nline 2\nline 3\nline 4\nline 5\n");

    assert_eq!(
        rolling.snapshot(3),
        Some(ToolProgress::Output {
            content: "line 3\nline 4\nline 5".to_owned(),
            omitted_lines: 2,
        })
    );
}

#[test]
fn rolling_output_handles_carriage_return_overwrites_and_split_crlf() {
    let mut rolling = TerminalOutput::new(4);
    rolling.push_bytes(b"step 1\r");
    rolling.push_bytes(b"\n10%\r50%\r100%");

    assert_eq!(
        rolling.snapshot(4),
        Some(ToolProgress::Output {
            content: "step 1\n100%".to_owned(),
            omitted_lines: 0,
        })
    );
}

#[test]
fn rolling_output_applies_split_cursor_moves_and_erases_to_redraw_multiple_lines() {
    let mut rolling = TerminalOutput::new(4);
    rolling.push_bytes(b"log\nlong first bar\nlong second bar\n\x1b[");
    rolling.push_bytes(b"2A\x1b[2Kfirst\n\rsecond\x1b[");
    rolling.push_bytes(b"K\n");

    assert_eq!(
        rolling.snapshot(4),
        Some(ToolProgress::Output {
            content: "log\nfirst\nsecond".to_owned(),
            omitted_lines: 0,
        })
    );
}

#[test]
fn rolling_output_handles_split_utf8_and_backspace_updates() {
    let mut rolling = TerminalOutput::new(4);
    let bytes = "进度: |\x08/".as_bytes();
    for byte in bytes {
        rolling.push_bytes(&[*byte]);
    }

    assert_eq!(
        rolling.snapshot(4),
        Some(ToolProgress::Output {
            content: "进度: /".to_owned(),
            omitted_lines: 0,
        })
    );
}

#[tokio::test]
async fn tmux_wait_applies_progress_redraws_without_changing_the_pane_log() {
    let Some(tool) = tmux_tool() else {
        return;
    };
    let session_id = spawned(
        tool.run_background(
            None,
            r"printf 'log\nstarting\rdone\033[K\n'".to_owned(),
        )
        .await
        .unwrap(),
    );
    // Even if the process has finished before wait starts, the final read
    // must go through the same renderer as the intermediate reads.
    wait_until_done(&tool, &session_id).await;
    let last_update = std::sync::Arc::new(std::sync::Mutex::new(None));
    let recorded = last_update.clone();
    let reporter = ToolProgressReporter::new(move |update| {
        *recorded.lock().unwrap() = Some(update);
    });

    assert_eq!(
        output(tool.wait(session_id.clone(), &reporter).await.unwrap()),
        "log\ndone\n",
    );
    assert_eq!(
        *last_update.lock().unwrap(),
        Some(ToolProgress::Output {
            content: "log\ndone".to_owned(),
            omitted_lines: 0,
        }),
    );

    let BashToolOutput::FilePath { path } = tool.log_path(session_id).await else {
        panic!("expected a log file path");
    };
    assert!(
        fs::read_to_string(path)
            .await
            .unwrap()
            .contains("starting\rdone\x1b[K")
    );
}

#[tokio::test]
async fn blocking_progress_replaces_redrawn_lines_but_preserves_raw_output() {
    let last_update = std::sync::Arc::new(std::sync::Mutex::new(None));
    let recorded = last_update.clone();
    let reporter = ToolProgressReporter::new(move |update| {
        *recorded.lock().unwrap() = Some(update);
    });

    let command = r"printf 'log\nfirst pass\nsecond pass\n\033[2A\033[Jon top\nsecond\n'";
    let result = run_blocking(command.to_owned(), false, &reporter)
        .await
        .unwrap();

    assert!(matches!(
        result,
        BashToolOutput::RanBlocking { output, exit_code: Some(0), .. }
            if output == "log\nfirst pass\nsecond pass\n\x1b[2A\x1b[Jon top\nsecond\n"
    ));
    assert_eq!(
        *last_update.lock().unwrap(),
        Some(ToolProgress::Output {
            content: "log\non top\nsecond".to_owned(),
            omitted_lines: 0,
        }),
    );
}

#[tokio::test]
async fn run_blocking_streams_rolling_output_while_running() {
    use std::sync::{Arc, Mutex};

    let updates: Arc<Mutex<Vec<ToolProgress>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&updates);
    let reporter = ToolProgressReporter::new(move |update| {
        recorded.lock().unwrap().push(update);
    });

    let command = "for i in $(seq 1 12); do echo \"line $i\"; sleep 0.02; done";
    let result = run_blocking(command.to_owned(), false, &reporter)
        .await
        .unwrap();

    assert!(matches!(
        result,
        BashToolOutput::RanBlocking {
            exit_code: Some(0),
            ..
        }
    ));

    let updates = updates.lock().unwrap();
    assert!(
        updates.len() >= 2,
        "expected multiple streaming progress updates, got {}",
        updates.len()
    );
    let Some(ToolProgress::Output {
        content,
        omitted_lines,
    }) = updates.last()
    else {
        panic!("expected trailing output progress");
    };
    assert_eq!(content.lines().count(), STREAM_WINDOW_LINES);
    assert_eq!(*omitted_lines, 12 - STREAM_WINDOW_LINES);
    assert!(content.ends_with("line 12"), "content was: {content:?}");
}

//! Presentation of bash tool calls and their results.

use serde_json::Value;

use super::BashToolOutput;
use crate::tool::{
    DisplayBlock, KeyValueEntry, Presentation, Presenter, ToolCall, ToolCallOutcome,
    ToolCallResult, ToolCallStatus, ToolProgress,
    presentation::{MAX_ERROR_CHARS, MAX_FIELD_CHARS, truncate_chars, value_to_display_block},
};

/// Head and tail lines kept for completed command output in verbose mode.
const VERBOSE_PREVIEW_EDGE_LINES: usize = 20;

pub struct BashPresenter;

impl BashPresenter {
    fn action(call: &ToolCall) -> Option<&str> {
        call.arguments.get("action").and_then(Value::as_str)
    }

    fn target(call: &ToolCall) -> Option<String> {
        let key = match Self::action(call) {
            Some("run_blocking" | "run_background") => "command",
            Some("log_file_path" | "send" | "view" | "wait" | "terminate") => "session_id",
            _ => return None,
        };

        let target = call
            .arguments
            .get(key)
            .and_then(Value::as_str)
            .filter(|target| !target.is_empty())?;
        let target = strip_ansi_escapes::strip(target.as_bytes());
        let target = String::from_utf8_lossy(&target)
            .replace('\r', "\\r")
            .replace('\n', "\\n")
            .replace('\t', "\\t");

        Some(truncate_chars(&target, MAX_FIELD_CHARS))
    }

    fn presentation(
        call: &ToolCall,
        status: ToolCallStatus,
        blocks: Vec<DisplayBlock>,
    ) -> Presentation {
        Presentation {
            call_id: call.id.clone(),
            name: "Bash".to_owned(),
            label: "built-in".to_owned(),
            target: Self::target(call),
            status,
            blocks,
        }
    }

    fn running_blocks(call: &ToolCall) -> Vec<DisplayBlock> {
        let summary = match Self::action(call) {
            Some("run_blocking" | "run_background") => return Vec::new(),
            Some("log_file_path") => "Reading session log path",
            Some("send") => "Sending input",
            Some("view") => "Reading session output",
            Some("wait") => "Waiting for session",
            Some("terminate") => "Terminating session",
            _ => {
                return vec![value_to_display_block(&call.arguments, "No Bash arguments")];
            }
        };

        vec![DisplayBlock::Summary(summary.to_owned())]
    }

    fn terminal_block(output: &str) -> Option<DisplayBlock> {
        let output = strip_ansi_escapes::strip(output.as_bytes());
        let output = String::from_utf8_lossy(&output)
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let output = output.trim_end_matches('\n');

        if output.is_empty() {
            return None;
        }

        let lines = output.lines().collect::<Vec<_>>();
        let content = if lines.len() <= PREVIEW_EDGE_LINES * 2 {
            lines.join("\n")
        } else {
            let omitted = lines.len() - PREVIEW_EDGE_LINES * 2;
            let (head, tail) = lines.split_at(PREVIEW_EDGE_LINES);
            let tail = &tail[tail.len() - PREVIEW_EDGE_LINES..];

            format!(
                "{}\n... +{omitted} lines\n{}",
                head.join("\n"),
                tail.join("\n")
            )
        };
        let visible_lines = content.lines().count().max(1);

        Some(DisplayBlock::CodeBlock {
            language: Some("console".to_owned()),
            content,
            truncated_lines: visible_lines,
            show_line_numbers: false,
            start_line_number: 1,
        })
    }

    fn command_blocks(output: &str, signal: Option<i32>) -> Vec<DisplayBlock> {
        let output = Self::terminal_block(output);
        let summary = if output.is_none() {
            "Command completed with no output"
        } else {
            "Command completed"
        };
        let mut blocks = vec![DisplayBlock::Summary(summary.to_owned())];
        let mut status = Vec::new();

        if let Some(signal) = signal {
            status.push(KeyValueEntry {
                key: "signal".to_owned(),
                value: signal.to_string(),
            });
        }
        if !status.is_empty() {
            blocks.push(DisplayBlock::KeyValue { entries: status });
        }

        if let Some(output) = output {
            blocks.push(output);
        }

        blocks
    }

    fn session_output_blocks(call: &ToolCall, output: &str) -> Vec<DisplayBlock> {
        let (summary, empty_summary) = match Self::action(call) {
            Some("wait") => ("Session finished", "Session finished with no output"),
            Some("view") => ("Read session output", "No new session output"),
            _ => ("Received session output", "No session output"),
        };

        let Some(output) = Self::terminal_block(output) else {
            return vec![DisplayBlock::Summary(empty_summary.to_owned())];
        };

        vec![DisplayBlock::Summary(summary.to_owned()), output]
    }

    fn failed(call: &ToolCall, message: &str) -> Presentation {
        let message = truncate_chars(message, MAX_ERROR_CHARS);

        Self::presentation(
            call,
            ToolCallStatus::Failed {
                message: message.clone(),
            },
            vec![DisplayBlock::Summary(message)],
        )
    }

    fn succeeded(call: &ToolCall, output: &Value) -> Presentation {
        let Ok(output) = serde_json::from_value::<BashToolOutput>(output.clone()) else {
            return Self::presentation(
                call,
                ToolCallStatus::Succeeded,
                vec![value_to_display_block(output, "Completed")],
            );
        };

        match output {
            BashToolOutput::FilePath { path } => Self::presentation(
                call,
                ToolCallStatus::Succeeded,
                vec![
                    DisplayBlock::Summary("Session log path".to_owned()),
                    DisplayBlock::KeyValue {
                        entries: vec![KeyValueEntry {
                            key: "path".to_owned(),
                            value: path,
                        }],
                    },
                ],
            ),
            BashToolOutput::Sent => Self::presentation(
                call,
                ToolCallStatus::Succeeded,
                vec![DisplayBlock::Summary("Input sent".to_owned())],
            ),
            BashToolOutput::Succeeded {
                summary,
                output_path,
                ..
            } => {
                let mut blocks = vec![DisplayBlock::Summary(summary)];

                if let Some(path) = output_path {
                    blocks.push(DisplayBlock::KeyValue {
                        entries: vec![KeyValueEntry {
                            key: "output_path".to_owned(),
                            value: path,
                        }],
                    });
                }

                Self::presentation(call, ToolCallStatus::Succeeded, blocks)
            }
            BashToolOutput::RanBlocking { output, signal, .. } => Self::presentation(
                call,
                ToolCallStatus::Succeeded,
                Self::command_blocks(&output, signal),
            ),
            BashToolOutput::Spawned { session_id } => Self::presentation(
                call,
                ToolCallStatus::Succeeded,
                vec![
                    DisplayBlock::Summary("Started background session".to_owned()),
                    DisplayBlock::KeyValue {
                        entries: vec![KeyValueEntry {
                            key: "session_id".to_owned(),
                            value: session_id,
                        }],
                    },
                ],
            ),
            BashToolOutput::Output { output, .. } => Self::presentation(
                call,
                ToolCallStatus::Succeeded,
                Self::session_output_blocks(call, &output),
            ),
            BashToolOutput::NoBusyCommand => {
                Self::failed(call, "No command is running in this session")
            }
            BashToolOutput::Terminated => Self::presentation(
                call,
                ToolCallStatus::Succeeded,
                vec![DisplayBlock::Summary("Session terminated".to_owned())],
            ),
            BashToolOutput::SessionBusy => Self::failed(call, "Session is busy"),
            BashToolOutput::SessionNotExist => Self::failed(call, "Session does not exist"),
        }
    }
}

impl Presenter for BashPresenter {
    fn running(&self, call: &ToolCall) -> Presentation {
        let (blocks, detail_blocks) = Self::running_blocks(call);
        Self::presentation(call, ToolCallStatus::Running, blocks, detail_blocks)
    }

    fn progress(&self, call: &ToolCall, update: &ToolProgress) -> Presentation {
        let (mut blocks, detail_blocks) = Self::running_blocks(call);

        match update {
            ToolProgress::Output {
                content,
                omitted_lines,
            } => {
                if let Some(block) = Self::streaming_block(content, *omitted_lines) {
                    blocks.push(block);
                }
            }
        }

        Self::presentation(call, ToolCallStatus::Running, blocks, detail_blocks)
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        match &result.outcome {
            ToolCallOutcome::Success(output) => Self::succeeded(call, output),
            ToolCallOutcome::Failure { message } => Self::failed(call, message),
        }
    }
}

use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;

use super::{ToolCall, ToolCallId, ToolCallOutcome, ToolCallResult};

/// Live progress reported by a running tool before it completes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolProgress {
    /// Rolling stdout/stderr tail captured while a command is still running.
    Output {
        content: String,
        omitted_lines: usize,
    },
}

/// Callback handle passed into tools that support streaming progress updates.
///
/// Updates are dispatched synchronously on the caller's task so dropping a
/// cancelled tool future immediately stops further running events.
#[derive(Clone, Default)]
pub struct ToolProgressReporter {
    callback: Option<Arc<dyn Fn(ToolProgress) + Send + Sync>>,
}

impl ToolProgressReporter {
    pub fn new(callback: impl Fn(ToolProgress) + Send + Sync + 'static) -> Self {
        Self {
            callback: Some(Arc::new(callback)),
        }
    }

    pub fn noop() -> Self {
        Self { callback: None }
    }

    pub fn report(&self, update: ToolProgress) {
        if let Some(callback) = &self.callback {
            callback(update);
        }
    }
}

pub trait Presenter: Send + Sync {
    fn running(&self, call: &ToolCall) -> Presentation;

    fn progress(&self, call: &ToolCall, _update: &ToolProgress) -> Presentation {
        self.running(call)
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation;
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ToolCallStatus {
    Running,
    Succeeded,
    Failed { message: String },
}

#[derive(Debug, Clone, Serialize)]
pub struct KeyValueEntry {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Removed,
    Added,
    Context,
}

/// One line of a diff, carrying its own kind so the view never has to recover it
/// from the rendered text. A context line whose content begins with `-` would be
/// indistinguishable from a removal otherwise.
#[derive(Debug, Clone, Serialize)]
pub struct DiffLine {
    /// The line's number in the file: the pre-edit number for a removal, the
    /// post-edit number otherwise.
    pub number: usize,
    pub kind: DiffLineKind,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum DisplayBlock {
    Summary(String),
    CodeBlock {
        language: Option<String>,
        content: String,
        truncated_lines: usize,
        show_line_numbers: bool,
        start_line_number: usize,
    },
    /// A diff, always shown whole — there is no truncation knob, because a
    /// partially shown edit cannot be audited.
    Diff {
        lines: Vec<DiffLine>,
    },
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    KeyValue {
        entries: Vec<KeyValueEntry>,
    },
    TextOutput {
        content: String,
        truncated_lines: usize,
    },
    /// An image rendered inline in the terminal transcript (e.g. via Kitty
    /// graphics protocol in Ghostty, with half-block fallback).
    Image {
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        caption: Option<String>,
        width: u32,
        height: u32,
        max_rows: u16,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct Presentation {
    pub call_id: ToolCallId,
    pub name: String,
    pub label: String,
    pub target: Option<String>,
    pub status: ToolCallStatus,
    /// Blocks always shown in both compact and verbose views (summaries,
    /// failures, live streaming previews while running).
    pub blocks: Vec<DisplayBlock>,
    /// Additional blocks revealed only in verbose mode (diffs, full command
    /// output, file/search previews, raw parameters/results).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detail_blocks: Vec<DisplayBlock>,
}

pub struct DefaultPresenter;

const MAX_PREVIEW_LINES: usize = 20;
const MAX_PREVIEW_CHARS: usize = 4_000;
pub(super) const MAX_FIELD_CHARS: usize = 160;
pub(super) const MAX_ERROR_CHARS: usize = 500;
pub(super) const REDACTED: &str = "[REDACTED]";

pub(super) fn humanize_tool_name(name: &str) -> String {
    let words = name
        .split(|character: char| character == '_' || character == '-' || character.is_whitespace())
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut characters = word.chars();
            match characters.next() {
                Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>();

    if words.is_empty() {
        "Tool".to_owned()
    } else {
        words.join(" ")
    }
}

fn is_sensitive_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().replace('-', "_").as_str(),
        "password"
            | "passwd"
            | "secret"
            | "token"
            | "api_key"
            | "apikey"
            | "access_token"
            | "refresh_token"
            | "authorization"
            | "cookie"
            | "set_cookie"
            | "credential"
            | "credentials"
            | "private_key"
    )
}

fn redact_sensitive(value: &Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, value)| {
                    let value = if is_sensitive_key(key) {
                        Value::String(REDACTED.to_owned())
                    } else {
                        redact_sensitive(value)
                    };
                    (key.clone(), value)
                })
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.iter().map(redact_sensitive).collect()),
        value => value.clone(),
    }
}

pub(super) fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_owned();
    }

    let mut output = input.chars().take(max_chars).collect::<String>();
    output.push_str("… [truncated]");
    output
}

pub(super) fn truncate_preview(input: &str) -> (String, usize) {
    let lines = input.lines().collect::<Vec<_>>();
    let visible_lines = lines.len().min(MAX_PREVIEW_LINES);
    let mut output = lines[..visible_lines].join("\n");
    let omitted_lines = lines.len().saturating_sub(visible_lines);
    let was_char_truncated = output.chars().count() > MAX_PREVIEW_CHARS;

    if was_char_truncated {
        output = output.chars().take(MAX_PREVIEW_CHARS).collect();
    }

    if omitted_lines > 0 || was_char_truncated {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str("… [truncated]");
    }

    (output, omitted_lines + usize::from(was_char_truncated))
}

fn format_field_value(value: &Value) -> String {
    let formatted = match value {
        Value::String(value) => value.replace('\n', "\\n"),
        value => serde_json::to_string(value).unwrap_or_else(|_| "<unrenderable JSON>".to_owned()),
    };

    truncate_chars(&formatted, MAX_FIELD_CHARS)
}

pub(super) fn value_to_display_block(value: &Value, empty_summary: &str) -> DisplayBlock {
    let value = redact_sensitive(value);

    match value {
        Value::Object(object) if object.is_empty() => {
            DisplayBlock::Summary(empty_summary.to_owned())
        }
        Value::Object(object) => {
            let mut entries = object
                .into_iter()
                .map(|(key, value)| KeyValueEntry {
                    key,
                    value: format_field_value(&value),
                })
                .collect::<Vec<_>>();
            entries.sort_unstable_by(|left, right| left.key.cmp(&right.key));

            DisplayBlock::KeyValue { entries }
        }
        Value::String(content) => {
            let (content, truncated_lines) = truncate_preview(&content);
            DisplayBlock::TextOutput {
                content,
                truncated_lines,
            }
        }
        value => {
            let content = serde_json::to_string_pretty(&value)
                .unwrap_or_else(|_| "<unrenderable JSON>".to_owned());
            let (content, truncated_lines) = truncate_preview(&content);
            DisplayBlock::TextOutput {
                content,
                truncated_lines,
            }
        }
    }
}

fn default_presentation(
    call: &ToolCall,
    status: ToolCallStatus,
    blocks: Vec<DisplayBlock>,
    detail_blocks: Vec<DisplayBlock>,
) -> Presentation {
    Presentation {
        call_id: call.id.clone(),
        name: humanize_tool_name(&call.name),
        label: "tool".to_owned(),
        target: None,
        status,
        blocks,
        detail_blocks,
    }
}

impl Presenter for DefaultPresenter {
    fn running(&self, call: &ToolCall) -> Presentation {
        default_presentation(
            call,
            ToolCallStatus::Running,
            Vec::new(),
            vec![value_to_display_block(&call.arguments, "No arguments")],
        )
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        match &result.outcome {
            ToolCallOutcome::Success(output) => {
                let detail = value_to_display_block(output, "Completed");
                let detail_blocks = match detail {
                    DisplayBlock::Summary(ref summary) if summary == "Completed" => Vec::new(),
                    block => vec![block],
                };

                default_presentation(
                    call,
                    ToolCallStatus::Succeeded,
                    vec![DisplayBlock::Summary("Completed".to_owned())],
                    detail_blocks,
                )
            }
            ToolCallOutcome::Failure { message } => {
                let message = truncate_chars(message, MAX_ERROR_CHARS);

                default_presentation(
                    call,
                    ToolCallStatus::Failed { message },
                    vec![DisplayBlock::Summary("Tool execution failed".to_owned())],
                    Vec::new(),
                )
            }
        }
    }
}

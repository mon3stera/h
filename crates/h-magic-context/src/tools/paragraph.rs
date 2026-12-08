//! Context paragraph control tools: `ctx_reduce` and `ctx_expand`.
//!
//! Every message in a session carries a monotonic paragraph number `§N§`
//! persisted in SQLite. Models call `ctx_reduce` to fold obsolete messages out
//! of the active context window (and out of organizer input), and `ctx_expand`
//! to recover the verbatim original text of any paragraph by number or range.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use h_core::tool::{
    DisplayBlock, Presentation, Presenter, Summary, ToolCall, ToolCallOutcome, ToolCallResult,
    ToolCallStatus, ToolOutput, TypedTool,
};

use crate::session_state::SessionRuntime;

const SUMMARY_VERSION: u32 = 1;
const MAX_PARAGRAPHS_PER_CALL: usize = 500;
const MAX_EXPAND_CHARS: usize = 32_768;

/// Accepts either a range string (`"1, 2, 4-10"`) or an array of numbers /
/// range strings (`[1, 2, "4-10"]`) so models can pass whichever form is most
/// natural.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ParagraphSpec {
    Single(i64),
    Text(String),
    List(Vec<ParagraphItem>),
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ParagraphItem {
    Number(i64),
    Range(String),
}

pub fn parse_paragraph_spec(spec: &ParagraphSpec) -> anyhow::Result<Vec<i64>> {
    let mut seqs = Vec::new();
    match spec {
        ParagraphSpec::Single(n) => push_single(*n, &mut seqs)?,
        ParagraphSpec::Text(s) => parse_text_ranges(s, &mut seqs)?,
        ParagraphSpec::List(items) => {
            for item in items {
                match item {
                    ParagraphItem::Number(n) => push_single(*n, &mut seqs)?,
                    ParagraphItem::Range(s) => parse_text_ranges(s, &mut seqs)?,
                }
            }
        }
    }

    seqs.sort_unstable();
    seqs.dedup();
    anyhow::ensure!(
        !seqs.is_empty(),
        "paragraph list must contain at least one positive paragraph number"
    );
    Ok(seqs)
}

fn push_single(n: i64, out: &mut Vec<i64>) -> anyhow::Result<()> {
    anyhow::ensure!(n >= 1, "paragraph number must be >= 1, got {n}");
    anyhow::ensure!(
        out.len() < MAX_PARAGRAPHS_PER_CALL,
        "at most {MAX_PARAGRAPHS_PER_CALL} paragraphs may be referenced per call"
    );
    out.push(n);
    Ok(())
}

fn parse_text_ranges(text: &str, out: &mut Vec<i64>) -> anyhow::Result<()> {
    for part in text.split([',', ';', ' ', '\n', '\t']) {
        let token = part.trim().trim_matches('§').trim();
        if token.is_empty() {
            continue;
        }
        if let Some((start_str, end_str)) = token.split_once('-') {
            let start: i64 = start_str
                .trim()
                .trim_matches('§')
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid paragraph range start in {token:?}"))?;
            let end: i64 = end_str
                .trim()
                .trim_matches('§')
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid paragraph range end in {token:?}"))?;
            anyhow::ensure!(
                start >= 1 && end >= start,
                "invalid paragraph range {start}-{end}"
            );
            let span = (end - start + 1) as usize;
            anyhow::ensure!(
                out.len().saturating_add(span) <= MAX_PARAGRAPHS_PER_CALL,
                "paragraph range exceeds the {MAX_PARAGRAPHS_PER_CALL}-paragraph per-call limit"
            );
            for n in start..=end {
                out.push(n);
            }
        } else {
            let n: i64 = token
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid paragraph number {token:?}"))?;
            push_single(n, out)?;
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct CtxReduceTool {
    runtime: Arc<SessionRuntime>,
}

impl CtxReduceTool {
    pub fn new(runtime: Arc<SessionRuntime>) -> Self {
        Self { runtime }
    }
}

#[derive(Clone, Deserialize, JsonSchema)]
pub struct CtxReduceArgs {
    /// Paragraph numbers or ranges to omit from future Organizer compaction input (e.g. `"1, 2, 4-10"` or `[1, 2, "4-10"]`). Does not mutate the current active conversation context.
    pub paragraphs: ParagraphSpec,
}

#[derive(Serialize)]
pub struct CtxReduceOutput {
    pub session_id: String,
    pub reduced: Vec<i64>,
    pub count: usize,
}

#[derive(Deserialize)]
struct ReduceSummary {
    count: usize,
}

#[async_trait::async_trait]
impl TypedTool for CtxReduceTool {
    type Arguments = CtxReduceArgs;
    type Output = CtxReduceOutput;

    fn name(&self) -> &'static str {
        "ctx_reduce"
    }

    fn description(&self) -> &'static str {
        "Mark specified paragraph numbers or ranges (`§N§`, e.g. `\"1, 2, 4-10\"`) as reduced so they are omitted directly from the Organizer's input during future Compartment compaction. Does not alter the live active context (preserving prompt cache); original text stays stored in SQLite and can be restored anytime via `ctx_expand`."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let seqs = parse_paragraph_spec(&args.paragraphs)?;
        let (session_id, reduced) = self.runtime.reduce_paragraphs(&seqs)?;
        let count = reduced.len();

        let summary = Summary::new(SUMMARY_VERSION, json!({ "count": count }));
        Ok(ToolOutput::new(CtxReduceOutput {
            session_id,
            reduced,
            count,
        })
        .with_summary(summary))
    }

    fn compact(&self, summary: &Summary) -> anyhow::Result<Option<String>> {
        let s = summary.deserialize::<ReduceSummary>(SUMMARY_VERSION)?;
        Ok(Some(format!("Reduced {} context paragraph(s).", s.count)))
    }
}

#[derive(Clone)]
pub struct CtxExpandTool {
    runtime: Arc<SessionRuntime>,
}

impl CtxExpandTool {
    pub fn new(runtime: Arc<SessionRuntime>) -> Self {
        Self { runtime }
    }
}

#[derive(Clone, Deserialize, JsonSchema)]
pub struct CtxExpandArgs {
    /// Paragraph number or range to restore verbatim from SQLite (e.g. `"1"` or `"1-10"`).
    pub paragraphs: ParagraphSpec,
}

#[derive(Serialize)]
pub struct ExpandedParagraph {
    pub seq: i64,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    pub content: String,
    pub was_reduced: bool,
}

#[derive(Serialize)]
pub struct CtxExpandOutput {
    pub session_id: String,
    pub paragraphs: Vec<ExpandedParagraph>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<i64>,
    pub truncated: bool,
}

#[derive(Deserialize)]
struct ExpandSummary {
    count: usize,
}

#[async_trait::async_trait]
impl TypedTool for CtxExpandTool {
    type Arguments = CtxExpandArgs;
    type Output = CtxExpandOutput;

    fn name(&self) -> &'static str {
        "ctx_expand"
    }

    fn description(&self) -> &'static str {
        "Recover the exact original text of one or more session paragraphs (`§N§`, e.g. `\"1\"` or `\"1-10\"`) from SQLite, including previously reduced or compacted paragraphs."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let seqs = parse_paragraph_spec(&args.paragraphs)?;
        let (session_id, rows, missing) = self.runtime.expand_paragraphs(&seqs)?;

        let mut remaining_chars = MAX_EXPAND_CHARS;
        let mut truncated = false;
        let mut paragraphs = Vec::with_capacity(rows.len());

        for row in rows {
            let char_len = row.content.chars().count();
            let content = if char_len <= remaining_chars {
                remaining_chars -= char_len;
                row.content
            } else {
                truncated = true;
                let cut: String = row.content.chars().take(remaining_chars).collect();
                remaining_chars = 0;
                format!("{cut}\n... [truncated; call ctx_expand with a narrower range]")
            };

            paragraphs.push(ExpandedParagraph {
                seq: row.seq,
                role: row.role,
                tool_name: row.tool_name,
                content,
                was_reduced: row.reduced,
            });

            if truncated {
                break;
            }
        }

        let count = paragraphs.len();
        let summary = Summary::new(SUMMARY_VERSION, json!({ "count": count }));
        Ok(ToolOutput::new(CtxExpandOutput {
            session_id,
            paragraphs,
            missing,
            truncated,
        })
        .with_summary(summary))
    }

    fn compact(&self, summary: &Summary) -> anyhow::Result<Option<String>> {
        let s = summary.deserialize::<ExpandSummary>(SUMMARY_VERSION)?;
        Ok(Some(format!("Expanded {} context paragraph(s).", s.count)))
    }
}

pub struct CtxReducePresenter;
pub struct CtxExpandPresenter;

impl Presenter for CtxReducePresenter {
    fn running(&self, call: &ToolCall) -> Presentation {
        presentation(
            call,
            "CtxReduce",
            paragraphs_target(call),
            ToolCallStatus::Running,
            Vec::new(),
        )
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        completed(
            call,
            result,
            "CtxReduce",
            paragraphs_target(call),
            "Failed to reduce paragraphs",
        )
    }
}

impl Presenter for CtxExpandPresenter {
    fn running(&self, call: &ToolCall) -> Presentation {
        presentation(
            call,
            "CtxExpand",
            paragraphs_target(call),
            ToolCallStatus::Running,
            Vec::new(),
        )
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        completed(
            call,
            result,
            "CtxExpand",
            paragraphs_target(call),
            "Failed to expand paragraphs",
        )
    }
}

fn completed(
    call: &ToolCall,
    result: &ToolCallResult,
    name: &str,
    target: Option<String>,
    failure: &str,
) -> Presentation {
    let (status, blocks) = match result.outcome() {
        ToolCallOutcome::Success(_) => (ToolCallStatus::Succeeded, Vec::new()),
        ToolCallOutcome::Failure { message } => (
            ToolCallStatus::Failed {
                message: message.clone(),
            },
            vec![DisplayBlock::Summary(failure.to_owned())],
        ),
    };
    presentation(call, name, target, status, blocks)
}

fn presentation(
    call: &ToolCall,
    name: &str,
    target: Option<String>,
    status: ToolCallStatus,
    blocks: Vec<DisplayBlock>,
) -> Presentation {
    Presentation {
        call_id: call.id().clone(),
        name: name.to_owned(),
        label: "context".to_owned(),
        target,
        status,
        blocks,
        detail_blocks: Vec::new(),
    }
}

fn paragraphs_target(call: &ToolCall) -> Option<String> {
    match call.arguments().get("paragraphs")? {
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

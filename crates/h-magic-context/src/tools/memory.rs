//! Memory tools: `ctx_memory` (write/update), `ctx_search` (hybrid recall or
//! exact id lookup returning full content), and `ctx_delete` (delete by id).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use h_core::tool::{
    DisplayBlock, Presentation, Presenter, Summary, ToolCall, ToolCallOutcome, ToolCallResult,
    ToolCallStatus, ToolOutput, TypedTool,
};

use crate::{
    db::{NewMemory, UpdateMemory},
    recall::{RecallEngine, RecallHit},
    score::MemoryCategory,
};

const SUMMARY_VERSION: u32 = 1;
const DEFAULT_SEARCH_LIMIT: usize = 10;
const DEFAULT_IMPORTANCE: f64 = 6.0;
const MAX_SUMMARY_CHARS: usize = 300;
const MAX_CONTENT_CHARS: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemoryWriteMethod {
    Write,
    Update,
}

#[derive(Clone)]
pub struct CtxMemoryTool {
    recall: RecallEngine,
    scope_path: String,
}

impl CtxMemoryTool {
    pub fn new(recall: RecallEngine, scope_path: impl Into<String>) -> Self {
        Self {
            recall,
            scope_path: scope_path.into(),
        }
    }
}

#[derive(Clone, Deserialize, JsonSchema)]
pub struct CtxMemoryArgs {
    /// Operation mode: `write` creates a new memory; `update` replaces an existing one by `id`.
    pub method: MemoryWriteMethod,
    /// Existing memory id. Required when `method` is `update`; omit when `method` is `write`.
    #[serde(default)]
    pub id: Option<i64>,
    /// Concise single-line summary shown in `<project_memories>` (max 300 chars).
    pub summary: String,
    /// Full memory body stored in SQLite and returned by `ctx_search`.
    pub content: String,
    /// Memory category. Only `PREFERENCES` is shared globally across projects; all other categories are scoped to the current project directory.
    pub category: MemoryCategory,
    /// Optional initial importance `I_0` in `[0, 10]` (defaults to 6.0 on write; keeps existing value on update when omitted).
    #[serde(default)]
    pub importance: Option<f64>,
}

#[derive(Serialize)]
pub struct CtxMemoryOutput {
    pub id: i64,
    pub method: MemoryWriteMethod,
    pub category: MemoryCategory,
    pub scope_path: Option<String>,
    pub summary: String,
    pub importance: f64,
}

#[derive(Deserialize)]
struct MemoryToolSummary {
    id: i64,
    method: MemoryWriteMethod,
    category: MemoryCategory,
}

#[async_trait::async_trait]
impl TypedTool for CtxMemoryTool {
    type Arguments = CtxMemoryArgs;
    type Output = CtxMemoryOutput;

    fn name(&self) -> &'static str {
        "ctx_memory"
    }

    fn description(&self) -> &'static str {
        "Create (`method: \"write\"`) or update (`method: \"update\"`) a persistent memory entry. Always call `ctx_search` first to check for similar or conflicting memories and update/delete outdated ones instead of duplicating. Categories: ARCHITECTURE, CONSTRAINTS, CONVENTIONS, PREFERENCES (global), ENVIRONMENT."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let summary = one_line(&args.summary);
        let content = args.content.trim().to_owned();

        anyhow::ensure!(!summary.is_empty(), "memory summary must not be empty");
        anyhow::ensure!(
            summary.chars().count() <= MAX_SUMMARY_CHARS,
            "memory summary exceeds {MAX_SUMMARY_CHARS} characters"
        );
        anyhow::ensure!(!content.is_empty(), "memory content must not be empty");
        anyhow::ensure!(
            content.chars().count() <= MAX_CONTENT_CHARS,
            "memory content exceeds {MAX_CONTENT_CHARS} characters"
        );

        let record = match args.method {
            MemoryWriteMethod::Write => {
                anyhow::ensure!(
                    args.id.is_none(),
                    "id must be omitted when method is \"write\""
                );
                self.recall
                    .write_memory(NewMemory {
                        category: args.category,
                        scope_path: self.scope_path.clone(),
                        summary,
                        content,
                        importance: args.importance.unwrap_or(DEFAULT_IMPORTANCE),
                    })
                    .await?
            }
            MemoryWriteMethod::Update => {
                let id = args
                    .id
                    .ok_or_else(|| anyhow::anyhow!("id is required when method is \"update\""))?;
                self.recall
                    .update_memory(UpdateMemory {
                        id,
                        category: args.category,
                        scope_path: self.scope_path.clone(),
                        summary,
                        content,
                        importance: args.importance,
                    })
                    .await?
            }
        };

        let summary_meta = Summary::new(
            SUMMARY_VERSION,
            json!({
                "id": record.id,
                "method": args.method,
                "category": record.category,
            }),
        );

        Ok(ToolOutput::new(CtxMemoryOutput {
            id: record.id,
            method: args.method,
            category: record.category,
            scope_path: record.scope_path,
            summary: record.summary,
            importance: record.importance,
        })
        .with_summary(summary_meta))
    }

    fn compact(&self, summary: &Summary) -> anyhow::Result<Option<String>> {
        let s = summary.deserialize::<MemoryToolSummary>(SUMMARY_VERSION)?;
        let verb = match s.method {
            MemoryWriteMethod::Write => "Created",
            MemoryWriteMethod::Update => "Updated",
        };
        Ok(Some(format!(
            "{verb} {} memory #{}.",
            s.category.as_str(),
            s.id
        )))
    }
}

#[derive(Clone)]
pub struct CtxSearchTool {
    recall: RecallEngine,
    scope_path: String,
}

impl CtxSearchTool {
    pub fn new(recall: RecallEngine, scope_path: impl Into<String>) -> Self {
        Self {
            recall,
            scope_path: scope_path.into(),
        }
    }
}

#[derive(Clone, Deserialize, JsonSchema)]
pub struct CtxSearchArgs {
    /// Search keywords (hybrid FTS5 + optional vector + RRF + optional rerank). Searches both active and archived memories in this project and global PREFERENCES.
    #[serde(default)]
    pub keywords: Option<String>,
    /// Direct lookup of a specific memory by id, returning its full content.
    #[serde(default)]
    pub id: Option<i64>,
    /// Optional category filter when searching by keywords.
    #[serde(default)]
    pub category: Option<MemoryCategory>,
    /// Maximum results to return (default 10, max 50).
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Serialize)]
pub struct CtxSearchOutput {
    pub results: Vec<RecallHit>,
}

#[derive(Deserialize)]
struct SearchToolSummary {
    query: String,
    count: usize,
}

#[async_trait::async_trait]
impl TypedTool for CtxSearchTool {
    type Arguments = CtxSearchArgs;
    type Output = CtxSearchOutput;

    fn name(&self) -> &'static str {
        "ctx_search"
    }

    fn description(&self) -> &'static str {
        "Recall persistent memories (returning full content) by `keywords`, exact `id`, `category`, or omit all filters to list top memories in scope. Searches both active and archived memories; recalling an archived memory automatically restores it to active status. Always call this before `ctx_memory`."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let limit = args.limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
        let trimmed_keywords = args
            .keywords
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let (label, results) = match (args.id, trimmed_keywords) {
            (Some(id), _) => {
                let hits = self
                    .recall
                    .get_by_id(id, true)?
                    .into_iter()
                    .collect::<Vec<_>>();
                (format!("#{id}"), hits)
            }
            (None, Some(keywords)) => {
                let hits = self
                    .recall
                    .search(&self.scope_path, keywords, args.category, limit, true)
                    .await?;
                (keywords.to_owned(), hits)
            }
            (None, None) => {
                let hits = self
                    .recall
                    .list(&self.scope_path, args.category, limit, true)?;
                let label = args
                    .category
                    .map_or_else(|| "all".to_owned(), |cat| cat.as_str().to_owned());
                (label, hits)
            }
        };

        let summary = Summary::new(
            SUMMARY_VERSION,
            json!({
                "query": label,
                "count": results.len(),
            }),
        );

        Ok(ToolOutput::new(CtxSearchOutput { results }).with_summary(summary))
    }

    fn compact(&self, summary: &Summary) -> anyhow::Result<Option<String>> {
        let s = summary.deserialize::<SearchToolSummary>(SUMMARY_VERSION)?;
        Ok(Some(format!(
            "Searched memory for {:?} ({} results).",
            s.query, s.count
        )))
    }
}

#[derive(Clone)]
pub struct CtxDeleteTool {
    recall: RecallEngine,
}

impl CtxDeleteTool {
    pub fn new(recall: RecallEngine) -> Self {
        Self { recall }
    }
}

#[derive(Clone, Deserialize, JsonSchema)]
pub struct CtxDeleteArgs {
    /// Numeric id of the memory to delete.
    pub id: i64,
}

#[derive(Serialize)]
pub struct CtxDeleteOutput {
    pub id: i64,
    pub deleted: bool,
}

#[derive(Deserialize)]
struct DeleteToolSummary {
    id: i64,
    deleted: bool,
}

#[async_trait::async_trait]
impl TypedTool for CtxDeleteTool {
    type Arguments = CtxDeleteArgs;
    type Output = CtxDeleteOutput;

    fn name(&self) -> &'static str {
        "ctx_delete"
    }

    fn description(&self) -> &'static str {
        "Permanently delete an obsolete or incorrect memory entry by its numeric `id`."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let deleted = self.recall.delete_memory(args.id)?;
        let summary = Summary::new(
            SUMMARY_VERSION,
            json!({
                "id": args.id,
                "deleted": deleted,
            }),
        );
        Ok(ToolOutput::new(CtxDeleteOutput {
            id: args.id,
            deleted,
        })
        .with_summary(summary))
    }

    fn compact(&self, summary: &Summary) -> anyhow::Result<Option<String>> {
        let s = summary.deserialize::<DeleteToolSummary>(SUMMARY_VERSION)?;
        if s.deleted {
            Ok(Some(format!("Deleted memory #{}.", s.id)))
        } else {
            Ok(Some(format!("Memory #{} was not found.", s.id)))
        }
    }
}

pub struct CtxMemoryPresenter;
pub struct CtxSearchPresenter;
pub struct CtxDeletePresenter;

impl Presenter for CtxMemoryPresenter {
    fn running(&self, call: &ToolCall) -> Presentation {
        presentation(
            call,
            "CtxMemory",
            memory_target(call),
            ToolCallStatus::Running,
            Vec::new(),
        )
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        completed(
            call,
            result,
            "CtxMemory",
            memory_target(call),
            "Failed to save memory",
            |output| saved_memory_details(call, output),
        )
    }
}

impl Presenter for CtxSearchPresenter {
    fn running(&self, call: &ToolCall) -> Presentation {
        presentation(
            call,
            "CtxSearch",
            search_target(call),
            ToolCallStatus::Running,
            Vec::new(),
        )
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        completed(
            call,
            result,
            "CtxSearch",
            search_target(call),
            "Failed to search memory",
            search_details,
        )
    }
}

impl Presenter for CtxDeletePresenter {
    fn running(&self, call: &ToolCall) -> Presentation {
        presentation(
            call,
            "CtxDelete",
            id_target(call),
            ToolCallStatus::Running,
            Vec::new(),
        )
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        completed(
            call,
            result,
            "CtxDelete",
            id_target(call),
            "Failed to delete memory",
            |_| Vec::new(),
        )
    }
}

fn completed(
    call: &ToolCall,
    result: &ToolCallResult,
    name: &str,
    target: Option<String>,
    failure: &str,
    details: impl FnOnce(&Value) -> Vec<DisplayBlock>,
) -> Presentation {
    match result.outcome() {
        ToolCallOutcome::Success(output) => {
            let mut view = presentation(call, name, target, ToolCallStatus::Succeeded, Vec::new());
            view.detail_blocks = details(output);
            view
        }
        ToolCallOutcome::Failure { message } => presentation(
            call,
            name,
            target,
            ToolCallStatus::Failed {
                message: message.clone(),
            },
            vec![DisplayBlock::Summary(failure.to_owned())],
        ),
    }
}

#[derive(Deserialize)]
struct MemoryDetails<'a> {
    id: i64,
    category: MemoryCategory,
    summary: &'a str,
}

impl MemoryDetails<'_> {
    fn into_block(self) -> DisplayBlock {
        DisplayBlock::Summary(format!(
            "#{} [{}] {}",
            self.id,
            self.category.as_str(),
            self.summary,
        ))
    }
}

#[derive(Deserialize)]
struct SearchDetails<'a> {
    #[serde(borrow)]
    results: Vec<MemoryDetails<'a>>,
}

fn search_details(output: &Value) -> Vec<DisplayBlock> {
    let Ok(search) = SearchDetails::deserialize(output) else {
        return Vec::new();
    };
    if search.results.is_empty() {
        return vec![DisplayBlock::Summary("No memories found".to_owned())];
    }
    search
        .results
        .into_iter()
        .map(MemoryDetails::into_block)
        .collect()
}

fn saved_memory_details(call: &ToolCall, output: &Value) -> Vec<DisplayBlock> {
    let Ok(memory) = MemoryDetails::deserialize(output) else {
        return Vec::new();
    };
    let mut blocks = vec![memory.into_block()];
    // The successful response contains the stored metadata, but does not echo
    // the body. Use the same trimmed argument that is persisted by the tool.
    if let Some(content) = call.arguments().get("content").and_then(Value::as_str) {
        blocks.push(DisplayBlock::TextOutput {
            content: content.trim().to_owned(),
            truncated_lines: 0,
        });
    }
    blocks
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

fn memory_target(call: &ToolCall) -> Option<String> {
    let method = call
        .arguments()
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("write");
    if let Some(id) = call.arguments().get("id").and_then(Value::as_i64) {
        return Some(format!("{method} #{id}"));
    }
    let category = call
        .arguments()
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("memory");
    Some(format!("{method} {category}"))
}

fn search_target(call: &ToolCall) -> Option<String> {
    if let Some(id) = call.arguments().get("id").and_then(Value::as_i64) {
        return Some(format!("#{id}"));
    }
    let keywords = call
        .arguments()
        .get("keywords")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let category = call
        .arguments()
        .get("category")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match (keywords, category) {
        (Some(kw), Some(cat)) => Some(format!("{kw} [{cat}]")),
        (Some(kw), None) => Some(kw.to_owned()),
        (None, Some(cat)) => Some(cat.to_owned()),
        (None, None) => Some("all".to_owned()),
    }
}

fn id_target(call: &ToolCall) -> Option<String> {
    call.arguments()
        .get("id")
        .and_then(Value::as_i64)
        .map(|id| format!("#{id}"))
}

fn one_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

//! Primary-agent management tools for depth-1 subagents:
//! `subagent_spawn`, `subagent_status`, `subagent_wait`, `subagent_send`, `subagent_kill`.

use std::{sync::Arc, time::Duration};

use h_core::{
    config::ReasoningEffort,
    tool::{
        DisplayBlock, Presentation, Presenter, Summary, ToolCall, ToolCallOutcome, ToolCallResult,
        ToolCallStatus, ToolOutput, TypedTool,
    },
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::manager::{SpawnSpec, SubagentManager, SubagentSnapshot, WaitMode, WaitOutcome};

const SUMMARY_VERSION: u32 = 1;
const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 60;
const MAX_WAIT_TIMEOUT_SECS: u64 = 600;

// ---------------------------------------------------------------------------
// subagent_spawn
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct SubagentSpawnTool {
    manager: Arc<SubagentManager>,
}

impl SubagentSpawnTool {
    pub fn new(manager: Arc<SubagentManager>) -> Self {
        Self { manager }
    }
}

#[derive(Clone, Deserialize, JsonSchema)]
pub struct SubagentSpawnArgs {
    /// Short display name for the subagent (e.g. "Reviewer", "Explorer", "TestRunner").
    pub name: String,
    /// Clear task prompt describing what the subagent owns and what to return.
    pub prompt: String,
    /// Explicit list of tool names to grant the subagent (defaults to `["read_file", "grep"]`). `ask`, `subagent_*`, and `tool_expand` cannot be delegated.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// Model selection: `"inherit"` (default), `"aux"` (compact/auxiliary model), or an explicit model name on the same upstream.
    #[serde(default)]
    pub model: Option<String>,
    /// Optional thinking/reasoning effort override for this subagent (defaults to inheriting the primary model's effort).
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional cap on model request rounds per turn. Omit (default) for no step limit.
    #[serde(default)]
    pub max_requests: Option<usize>,
}

#[derive(Deserialize)]
struct SpawnSummary {
    id: String,
    name: String,
    model: String,
}

#[async_trait::async_trait]
impl TypedTool for SubagentSpawnTool {
    type Arguments = SubagentSpawnArgs;
    type Output = SubagentSnapshot;

    fn name(&self) -> &'static str {
        "subagent_spawn"
    }

    fn description(&self) -> &'static str {
        "Spawn a depth-1 background subagent with an isolated context and an explicit tool allowlist. Returns immediately with its `id` so you can spawn multiple subagents in parallel, inspect them via `subagent_status`, wait with `subagent_wait`, follow up via `subagent_send`, or stop them via `subagent_kill`."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let snapshot = self.manager.spawn(SpawnSpec {
            name: args.name,
            prompt: args.prompt,
            tools: args.tools,
            model: args.model,
            reasoning_effort: args.reasoning_effort,
            max_requests: args.max_requests,
        })?;

        let summary = Summary::new(
            SUMMARY_VERSION,
            json!({
                "id": snapshot.id,
                "name": snapshot.name,
                "model": snapshot.model,
            }),
        );

        Ok(ToolOutput::new(snapshot).with_summary(summary))
    }

    fn compact(&self, summary: &Summary) -> anyhow::Result<Option<String>> {
        let s = summary.deserialize::<SpawnSummary>(SUMMARY_VERSION)?;
        Ok(Some(format!(
            "Spawned subagent {} ({}, model={}).",
            s.name, s.id, s.model
        )))
    }
}

pub struct SubagentSpawnPresenter;

impl Presenter for SubagentSpawnPresenter {
    fn running(&self, call: &ToolCall) -> Presentation {
        presentation(
            call,
            "SubagentSpawn",
            name_target(call),
            ToolCallStatus::Running,
            Vec::new(),
        )
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        let (status, blocks) = match result.outcome() {
            ToolCallOutcome::Success(val) => {
                let id = val.get("id").and_then(Value::as_str).unwrap_or("?");
                let model = val.get("model").and_then(Value::as_str).unwrap_or("?");
                let effort = val
                    .get("thinking_effort")
                    .and_then(Value::as_str)
                    .map(|e| format!(" · {e}"))
                    .unwrap_or_default();
                let tools_count = val
                    .get("tools")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                (
                    ToolCallStatus::Succeeded,
                    vec![DisplayBlock::Summary(format!(
                        "Started {id} ({model}{effort}, {tools_count} tools)"
                    ))],
                )
            }
            ToolCallOutcome::Failure { message } => (
                ToolCallStatus::Failed {
                    message: message.clone(),
                },
                vec![DisplayBlock::Summary("Failed to spawn subagent".to_owned())],
            ),
        };
        presentation(call, "SubagentSpawn", name_target(call), status, blocks)
    }
}

// ---------------------------------------------------------------------------
// subagent_status
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct SubagentStatusTool {
    manager: Arc<SubagentManager>,
}

impl SubagentStatusTool {
    pub fn new(manager: Arc<SubagentManager>) -> Self {
        Self { manager }
    }
}

#[derive(Clone, Deserialize, JsonSchema)]
pub struct SubagentStatusArgs {
    /// Optional subagent id (e.g. `"sa_1"`). Omit to inspect all subagents.
    #[serde(default)]
    pub id: Option<String>,
}

#[derive(Serialize)]
pub struct SubagentStatusOutput {
    pub agents: Vec<SubagentSnapshot>,
}

#[async_trait::async_trait]
impl TypedTool for SubagentStatusTool {
    type Arguments = SubagentStatusArgs;
    type Output = SubagentStatusOutput;

    fn name(&self) -> &'static str {
        "subagent_status"
    }

    fn description(&self) -> &'static str {
        "Inspect live status, recent tool activity, token usage, final output, or error details for one subagent (`id`) or all subagents."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let agents = self.manager.status(args.id.as_deref())?;
        Ok(ToolOutput::new(SubagentStatusOutput { agents }))
    }
}

pub struct SubagentStatusPresenter;

impl Presenter for SubagentStatusPresenter {
    fn running(&self, call: &ToolCall) -> Presentation {
        presentation(
            call,
            "SubagentStatus",
            id_or_all_target(call),
            ToolCallStatus::Running,
            Vec::new(),
        )
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        let (status, blocks) = match result.outcome() {
            ToolCallOutcome::Success(val) => {
                let count = val
                    .get("agents")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                (
                    ToolCallStatus::Succeeded,
                    vec![DisplayBlock::Summary(format!("{count} subagent(s)"))],
                )
            }
            ToolCallOutcome::Failure { message } => (
                ToolCallStatus::Failed {
                    message: message.clone(),
                },
                vec![DisplayBlock::Summary(
                    "Failed to query subagent status".to_owned(),
                )],
            ),
        };
        presentation(
            call,
            "SubagentStatus",
            id_or_all_target(call),
            status,
            blocks,
        )
    }
}

// ---------------------------------------------------------------------------
// subagent_wait
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct SubagentWaitTool {
    manager: Arc<SubagentManager>,
}

impl SubagentWaitTool {
    pub fn new(manager: Arc<SubagentManager>) -> Self {
        Self { manager }
    }
}

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WaitModeArg {
    Any,
    All,
}

#[derive(Clone, Deserialize, JsonSchema)]
pub struct SubagentWaitArgs {
    /// Specific subagent ids to wait for. Omit to wait on all currently tracked subagents.
    #[serde(default)]
    pub ids: Option<Vec<String>>,
    /// `"any"` (default) returns as soon as any watched subagent finishes; `"all"` waits for all of them. In BOTH modes, any subagent entering `error` causes an immediate early return so you can react right away.
    #[serde(default)]
    pub wait_for: Option<WaitModeArg>,
    /// Maximum seconds to wait before returning current progress (default 60, max 600).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[async_trait::async_trait]
impl TypedTool for SubagentWaitTool {
    type Arguments = SubagentWaitArgs;
    type Output = WaitOutcome;

    fn name(&self) -> &'static str {
        "subagent_wait"
    }

    fn description(&self) -> &'static str {
        "Wait for background subagents to finish or fail. Always returns immediately if any watched subagent encounters an error, even when `wait_for` is `\"all\"`."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let mode = match args.wait_for.unwrap_or(WaitModeArg::Any) {
            WaitModeArg::Any => WaitMode::Any,
            WaitModeArg::All => WaitMode::All,
        };
        let timeout = Duration::from_secs(
            args.timeout_secs
                .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS)
                .clamp(1, MAX_WAIT_TIMEOUT_SECS),
        );
        let outcome = self.manager.wait(args.ids, mode, timeout).await?;
        Ok(ToolOutput::new(outcome))
    }
}

pub struct SubagentWaitPresenter;

impl Presenter for SubagentWaitPresenter {
    fn running(&self, call: &ToolCall) -> Presentation {
        presentation(
            call,
            "SubagentWait",
            ids_target(call),
            ToolCallStatus::Running,
            Vec::new(),
        )
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        let (status, blocks) = match result.outcome() {
            ToolCallOutcome::Success(val) => {
                let reason = val.get("reason").and_then(Value::as_str).unwrap_or("done");
                let has_error = val
                    .get("has_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let msg = if has_error {
                    format!("Returned early ({reason}: subagent error)")
                } else {
                    format!("Wait finished ({reason})")
                };
                (ToolCallStatus::Succeeded, vec![DisplayBlock::Summary(msg)])
            }
            ToolCallOutcome::Failure { message } => (
                ToolCallStatus::Failed {
                    message: message.clone(),
                },
                vec![DisplayBlock::Summary(
                    "Failed while waiting for subagents".to_owned(),
                )],
            ),
        };
        presentation(call, "SubagentWait", ids_target(call), status, blocks)
    }
}

// ---------------------------------------------------------------------------
// subagent_send
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct SubagentSendTool {
    manager: Arc<SubagentManager>,
}

impl SubagentSendTool {
    pub fn new(manager: Arc<SubagentManager>) -> Self {
        Self { manager }
    }
}

#[derive(Clone, Deserialize, JsonSchema)]
pub struct SubagentSendArgs {
    /// Target subagent id (e.g. `"sa_1"`).
    pub id: String,
    /// Follow-up prompt or corrective instruction to send to the subagent's preserved context.
    pub message: String,
}

#[async_trait::async_trait]
impl TypedTool for SubagentSendTool {
    type Arguments = SubagentSendArgs;
    type Output = SubagentSnapshot;

    fn name(&self) -> &'static str {
        "subagent_send"
    }

    fn description(&self) -> &'static str {
        "Send a follow-up message or retry instruction to an idle or errored subagent, resuming its preserved context in the background."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let snapshot = self.manager.send(&args.id, args.message).await?;
        Ok(ToolOutput::new(snapshot))
    }
}

pub struct SubagentSendPresenter;

impl Presenter for SubagentSendPresenter {
    fn running(&self, call: &ToolCall) -> Presentation {
        presentation(
            call,
            "SubagentSend",
            id_or_all_target(call),
            ToolCallStatus::Running,
            Vec::new(),
        )
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        let (status, blocks) = match result.outcome() {
            ToolCallOutcome::Success(val) => {
                let name = val.get("name").and_then(Value::as_str).unwrap_or("subagent");
                (
                    ToolCallStatus::Succeeded,
                    vec![DisplayBlock::Summary(format!("Resumed {name}"))],
                )
            }
            ToolCallOutcome::Failure { message } => (
                ToolCallStatus::Failed {
                    message: message.clone(),
                },
                vec![DisplayBlock::Summary(
                    "Failed to send message to subagent".to_owned(),
                )],
            ),
        };
        presentation(call, "SubagentSend", id_or_all_target(call), status, blocks)
    }
}

// ---------------------------------------------------------------------------
// subagent_kill
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct SubagentKillTool {
    manager: Arc<SubagentManager>,
}

impl SubagentKillTool {
    pub fn new(manager: Arc<SubagentManager>) -> Self {
        Self { manager }
    }
}

#[derive(Clone, Deserialize, JsonSchema)]
pub struct SubagentKillArgs {
    /// Subagent id to stop and remove (e.g. `"sa_1"`), or `"all"` to clear every subagent.
    pub id: String,
}

#[derive(Serialize)]
pub struct SubagentKillOutput {
    pub killed: Vec<String>,
}

#[async_trait::async_trait]
impl TypedTool for SubagentKillTool {
    type Arguments = SubagentKillArgs;
    type Output = SubagentKillOutput;

    fn name(&self) -> &'static str {
        "subagent_kill"
    }

    fn description(&self) -> &'static str {
        "Cancel and remove a background subagent by `id` (or `\"all\"`), clearing it from the status footer."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let killed = self.manager.kill(args.id.trim())?;
        Ok(ToolOutput::new(SubagentKillOutput { killed }))
    }
}

pub struct SubagentKillPresenter;

impl Presenter for SubagentKillPresenter {
    fn running(&self, call: &ToolCall) -> Presentation {
        presentation(
            call,
            "SubagentKill",
            id_or_all_target(call),
            ToolCallStatus::Running,
            Vec::new(),
        )
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        let (status, blocks) = match result.outcome() {
            ToolCallOutcome::Success(val) => {
                let killed: Vec<&str> = val
                    .get("killed")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let summary = if killed.is_empty() {
                    "No subagents running".to_owned()
                } else {
                    format!("Stopped {}", killed.join(", "))
                };
                (ToolCallStatus::Succeeded, vec![DisplayBlock::Summary(summary)])
            }
            ToolCallOutcome::Failure { message } => (
                ToolCallStatus::Failed {
                    message: message.clone(),
                },
                vec![DisplayBlock::Summary("Failed to kill subagent".to_owned())],
            ),
        };
        presentation(call, "SubagentKill", id_or_all_target(call), status, blocks)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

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
        label: "subagent".to_owned(),
        target,
        status,
        blocks,
        detail_blocks: Vec::new(),
    }
}

fn name_target(call: &ToolCall) -> Option<String> {
    call.arguments()
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn id_or_all_target(call: &ToolCall) -> Option<String> {
    call.arguments()
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| Some("all".to_owned()))
}

fn ids_target(call: &ToolCall) -> Option<String> {
    if let Some(arr) = call.arguments().get("ids").and_then(Value::as_array) {
        let list: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
        if !list.is_empty() {
            return Some(list.join(", "));
        }
    }
    call.arguments()
        .get("wait_for")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| Some("any".to_owned()))
}

//! Background Dreamer: verifies candidate `session_facts` and
//! `memory_stale_signals` against the actual repository and session history,
//! promoting verified facts into the `memories` table and resolving outdated
//! memories.

use std::sync::Arc;

use chrono::{Duration, Utc};
use chorda::Ctx;
use h_core::{
    event::AgentViewEvent,
    loop_plugin::ViewEvents,
    model::LlmService,
    tool::{
        DefaultPresenter, FileBufferStore, GrepPresenter, GrepTool, ReadFilePresenter,
        ReadFileTool, ToolOutput, ToolSink, TypedTool,
    },
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    config::DreamerConfig,
    db::{CompartmentRow, Db, SessionFactRow, StaleSignalRow},
    recall::RecallEngine,
    tools::{
        CtxDeletePresenter, CtxDeleteTool, CtxMemoryPresenter, CtxMemoryTool, CtxSearchPresenter,
        CtxSearchTool, ParagraphSpec, parse_paragraph_spec,
    },
};

const DREAM_LEASE_SECS: i64 = 600;

pub const DREAMER_SYSTEM_PROMPT: &str = "\
You are the background Dreamer for an AI coding assistant's memory system.
Your job is to act as a strict, high-signal curator: evaluate candidate `session_facts` and `memory_stale_signals` from a finished or idle session, promote ONLY genuinely high-value, durable knowledge into persistent memory, and clean up any contradicted or obsolete memories.

Available tools:
- Session inspection: `dream_list_pending`, `dream_read_compartments`, `dream_read_paragraphs`
- Read-only project verification: `read_file`, `grep`
- Memory operations: `ctx_search`, `ctx_memory`, `ctx_delete`, `dream_resolve_fact`, `dream_resolve_stale`

Admission Bar — High Re-discovery Cost ONLY:
Memory is expensive context. Before promoting ANY fact, ask: \"Would a future agent struggle to rediscover this from the codebase alone?\"
- ACCEPT only durable knowledge with high re-discovery cost:
  - Decision rationale & trade-offs (WHY an approach was chosen or WHY a tempting alternative was rejected, non-obvious invariants)
  - Hard-won gotchas & pitfalls (subtle bugs, concurrency/lifecycle hazards, upstream API quirks, non-obvious failure modes)
  - User preferences, workflow rules, and explicit conventions not enforced by code
  - Environment, build, or tooling quirks (proxy/runtime/OS-specific behaviors)
- REJECT by default (do NOT promote):
  - Anything easily rediscovered with a single `rg`, `ls`, or quick file read (file layouts, struct/function/test names, enum variants, Cargo feature lists, constant values like `MAX_ROWS = 5`, straightforward code summaries)
  - Wrong claims, unverified speculation, secrets/credentials, and one-off task progress or session metrics
- ZERO PROMOTIONS IS NORMAL: Rejecting most — or even ALL (0 promoted) — pending facts is healthy and expected. Never lower the bar just to produce memories.

No Volatile Details:
- NEVER store details that rot on the next commit: file line counts, line numbers, test counts, hunk statistics, specific test function names, or mutable literal thresholds.
- If a fact mixes a durable insight with volatile numbers/line references, strip all volatile details before writing the memory.

One Memory, One Topic (Strict Merge Boundary):
- ALWAYS call `ctx_search` before writing to check existing memories.
- Use `ctx_memory(method=\"update\", id=...)` ONLY when the new fact answers the EXACT SAME specific question or updates/refines/corrects the SAME atomic topic (e.g., same decision, same pitfall, same preference).
- NEVER bundle unrelated or merely adjacent topics into one memory just because they live in the same crate, module, or file. If it answers a different question, create a separate focused memory via `ctx_memory(method=\"write\")`.

Procedure:
1. Call `dream_list_pending` to retrieve every pending fact and stale signal for this session.
2. Apply the Admission Bar first: immediately reject low-value, easily-rediscoverable, volatile-only, or transient task facts without wasting turns.
3. For facts that pass the Admission Bar and make claims about the codebase, configuration, or behavior, verify them with `read_file` / `grep` and/or `dream_read_compartments` / `dream_read_paragraphs`. Reject anything contradicted or unverified.
4. For each verified high-value fact:
   - Strip volatile details (line numbers, line counts, test names/counts).
   - Call `ctx_search` first. Merge via `ctx_memory(method=\"update\", id=...)` ONLY if an existing memory covers the exact same topic; otherwise create a new atomic memory via `ctx_memory(method=\"write\")`.
   - Call `dream_resolve_fact(fact_id=..., decision=\"promoted\", promoted_memory_id=...)`.
5. For every rejected fact, call `dream_resolve_fact(fact_id=..., decision=\"rejected\", note=...)` with a brief reason (e.g., \"easily rediscoverable via grep\", \"volatile line count\", \"one-off task detail\").
6. For every pending stale signal:
   - Read the referenced memory via `ctx_search(id=...)` and verify against current evidence.
   - Update or delete it if confirmed stale (or if it no longer meets the Admission Bar), then call `dream_resolve_stale(signal_id=..., decision=\"resolved\" | \"dismissed\")`.
7. Finish with a brief summary of what was promoted (0 is fine), rejected, and resolved.";

#[derive(Clone, Debug)]
pub struct DreamReport {
    pub session_id: String,
    pub skipped_reason: Option<&'static str>,
    pub summary: String,
}

#[derive(Clone)]
pub struct DreamerRunner {
    db: Db,
    recall: RecallEngine,
    llm: LlmService,
    config: DreamerConfig,
    worker_id: String,
    ctx: Option<Ctx>,
}

impl DreamerRunner {
    pub fn new(db: Db, recall: RecallEngine, llm: LlmService, config: DreamerConfig) -> Self {
        Self {
            db,
            recall,
            llm,
            config,
            worker_id: format!("dreamer-{}", Uuid::new_v4()),
            ctx: None,
        }
    }

    /// Attaches the chorda kernel context so Dreamer broadcasts start/finish
    /// status notices onto [`ViewEvents`] when running inside an agent host.
    pub fn with_ctx(mut self, ctx: Ctx) -> Self {
        self.ctx = Some(ctx);
        self
    }

    fn emit_notice(&self, message: String) {
        if let Some(ctx) = &self.ctx
            && let Some(view_events) = ctx.get::<ViewEvents>()
        {
            view_events.broadcast(AgentViewEvent::Notice(message));
        }
    }
}

fn short_session_id(session_id: &str) -> String {
    session_id.chars().take(8).collect()
}

impl DreamerRunner {

    pub fn config(&self) -> &DreamerConfig {
        &self.config
    }

    /// Runs Dreamer on a single session if it has pending facts or stale
    /// signals and the SQLite lease can be acquired.
    pub async fn dream_session(
        &self,
        session_id: &str,
        scope_path: &str,
    ) -> anyhow::Result<DreamReport> {
        let pending_facts = self.db.list_pending_facts(session_id)?;
        let pending_stale = self.db.list_pending_stale_signals(session_id)?;
        if pending_facts.is_empty() && pending_stale.is_empty() {
            return Ok(DreamReport {
                session_id: session_id.to_owned(),
                skipped_reason: Some("nothing_pending"),
                summary: "No pending facts or stale signals.".to_owned(),
            });
        }

        if !self
            .db
            .try_acquire_dream_lease(session_id, &self.worker_id, DREAM_LEASE_SECS)?
        {
            return Ok(DreamReport {
                session_id: session_id.to_owned(),
                skipped_reason: Some("lease_held"),
                summary: "Another worker is already dreaming this session.".to_owned(),
            });
        }

        let total_facts = pending_facts.len();
        let total_stale = pending_stale.len();
        let short_id = short_session_id(session_id);

        tracing::info!(
            event = "magic_context.dreamer.started",
            session_id,
            pending_facts = total_facts,
            pending_stale = total_stale,
        );
        self.emit_notice(format!(
            "Dreaming started for session {short_id} ({total_facts} facts, {total_stale} stale)..."
        ));

        let tools = self.build_dreamer_tools(session_id, scope_path);
        let prompt = format!(
            "Carefully evaluate and resolve all pending session_facts ({total_facts}) and memory_stale_signals ({total_stale}) \
             for session `{session_id}` (project scope `{scope_path}`). Apply the high re-discovery cost admission bar strictly; \
             rejecting most or promoting 0 facts is completely normal."
        );

        let result = self
            .llm
            .0
            .run_subagent(
                self.config.model.as_deref(),
                DREAMER_SYSTEM_PROMPT.to_owned(),
                tools,
                prompt,
                self.config.max_turns.max(1),
            )
            .await;

        let mark_dreamed = result.is_ok();
        let _ = self
            .db
            .release_dream_lease(session_id, &self.worker_id, mark_dreamed);

        match result {
            Ok(summary) => {
                let remaining_facts = self
                    .db
                    .list_pending_facts(session_id)
                    .map(|rows| rows.len())
                    .unwrap_or(0);
                let remaining_stale = self
                    .db
                    .list_pending_stale_signals(session_id)
                    .map(|rows| rows.len())
                    .unwrap_or(0);
                let resolved_facts = total_facts.saturating_sub(remaining_facts);
                let resolved_stale = total_stale.saturating_sub(remaining_stale);

                tracing::info!(
                    event = "magic_context.dreamer.completed",
                    session_id,
                    resolved_facts,
                    resolved_stale,
                );
                self.emit_notice(format!(
                    "Dreaming finished for session {short_id} ({resolved_facts}/{total_facts} facts, {resolved_stale}/{total_stale} stale resolved)"
                ));
                Ok(DreamReport {
                    session_id: session_id.to_owned(),
                    skipped_reason: None,
                    summary,
                })
            }
            Err(error) => {
                tracing::warn!(
                    event = "magic_context.dreamer.failed",
                    session_id,
                    error = error.to_string(),
                );
                Err(error)
            }
        }
    }

    /// Scans all non-running sessions with pending facts/stale signals (optionally
    /// gated by `idle_minutes`) and runs Dreamer on each.
    pub async fn sweep_idle_sessions(
        &self,
        respect_idle_window: bool,
    ) -> anyhow::Result<Vec<DreamReport>> {
        let cutoff = if respect_idle_window {
            Some(Utc::now() - Duration::minutes(self.config.idle_minutes as i64))
        } else {
            None
        };

        let sessions = self.db.find_sessions_needing_dream(cutoff)?;
        let mut reports = Vec::with_capacity(sessions.len());

        for sess in sessions {
            match self.dream_session(&sess.session_id, &sess.scope_path).await {
                Ok(report) => reports.push(report),
                Err(error) => reports.push(DreamReport {
                    session_id: sess.session_id,
                    skipped_reason: Some("error"),
                    summary: format!("Dreamer failed: {error}"),
                }),
            }
        }

        Ok(reports)
    }

    /// Builds the strictly scoped Dreamer toolset:
    /// - Read-only project tools: `read_file`, `grep`
    /// - Session inspection: `dream_list_pending`, `dream_read_compartments`, `dream_read_paragraphs`
    /// - Memory DB tools: `ctx_search`, `ctx_memory`, `ctx_delete`, `dream_resolve_fact`, `dream_resolve_stale`
    pub fn build_dreamer_tools(&self, session_id: &str, scope_path: &str) -> ToolSink {
        let sink = ToolSink::new();

        // Read-only workspace inspection.
        sink.push_with_presenter(
            ReadFileTool::new(FileBufferStore::default()),
            ReadFilePresenter,
        );
        sink.push_with_presenter(GrepTool, GrepPresenter);

        // Session inspection & resolution tools.
        let sid = Arc::<str>::from(session_id);
        sink.push_with_presenter(
            DreamListPendingTool {
                db: self.db.clone(),
                session_id: Arc::clone(&sid),
            },
            DefaultPresenter,
        );
        sink.push_with_presenter(
            DreamReadCompartmentsTool {
                db: self.db.clone(),
                session_id: Arc::clone(&sid),
            },
            DefaultPresenter,
        );
        sink.push_with_presenter(
            DreamReadParagraphsTool {
                db: self.db.clone(),
                session_id: sid,
            },
            DefaultPresenter,
        );
        sink.push_with_presenter(
            DreamResolveFactTool {
                db: self.db.clone(),
            },
            DefaultPresenter,
        );
        sink.push_with_presenter(
            DreamResolveStaleTool {
                db: self.db.clone(),
            },
            DefaultPresenter,
        );

        // Memory DB tools.
        sink.push_with_presenter(
            CtxSearchTool::new(self.recall.clone(), scope_path),
            CtxSearchPresenter,
        );
        sink.push_with_presenter(
            CtxMemoryTool::new(self.recall.clone(), scope_path),
            CtxMemoryPresenter,
        );
        sink.push_with_presenter(CtxDeleteTool::new(self.recall.clone()), CtxDeletePresenter);

        sink
    }
}

#[derive(Clone)]
struct DreamListPendingTool {
    db: Db,
    session_id: Arc<str>,
}

#[derive(Clone, Deserialize, JsonSchema)]
struct EmptyArgs {}

#[derive(Serialize)]
struct PendingFactDto {
    id: i64,
    compartment_id: Option<i64>,
    fact: String,
    importance: f64,
}

#[derive(Serialize)]
struct PendingStaleDto {
    id: i64,
    memory_id: i64,
    reason: String,
}

#[derive(Serialize)]
struct DreamListPendingOutput {
    session_id: String,
    facts: Vec<PendingFactDto>,
    stale_signals: Vec<PendingStaleDto>,
}

#[async_trait::async_trait]
impl TypedTool for DreamListPendingTool {
    type Arguments = EmptyArgs;
    type Output = DreamListPendingOutput;

    fn name(&self) -> &'static str {
        "dream_list_pending"
    }

    fn description(&self) -> &'static str {
        "List all pending session_facts and memory_stale_signals awaiting verification for this session."
    }

    async fn call(&self, _args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let facts: Vec<PendingFactDto> = self
            .db
            .list_pending_facts(&self.session_id)?
            .into_iter()
            .map(|f: SessionFactRow| PendingFactDto {
                id: f.id,
                compartment_id: f.compartment_id,
                fact: f.fact,
                importance: f.importance,
            })
            .collect();
        let stale_signals: Vec<PendingStaleDto> = self
            .db
            .list_pending_stale_signals(&self.session_id)?
            .into_iter()
            .map(|s: StaleSignalRow| PendingStaleDto {
                id: s.id,
                memory_id: s.memory_id,
                reason: s.reason,
            })
            .collect();

        Ok(ToolOutput::new(DreamListPendingOutput {
            session_id: self.session_id.to_string(),
            facts,
            stale_signals,
        }))
    }
}

#[derive(Clone)]
struct DreamReadCompartmentsTool {
    db: Db,
    session_id: Arc<str>,
}

#[derive(Serialize)]
struct CompartmentDto {
    id: i64,
    seq: i64,
    title: String,
    episode_type: String,
    start_paragraph: i64,
    end_paragraph: i64,
    xml: String,
}

#[derive(Serialize)]
struct DreamReadCompartmentsOutput {
    compartments: Vec<CompartmentDto>,
}

#[async_trait::async_trait]
impl TypedTool for DreamReadCompartmentsTool {
    type Arguments = EmptyArgs;
    type Output = DreamReadCompartmentsOutput;

    fn name(&self) -> &'static str {
        "dream_read_compartments"
    }

    fn description(&self) -> &'static str {
        "Read all compartments (active and archived) recorded for this session."
    }

    async fn call(&self, _args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let compartments = self
            .db
            .load_compartments(&self.session_id, true)?
            .into_iter()
            .map(|c: CompartmentRow| CompartmentDto {
                id: c.id,
                seq: c.seq,
                title: c.title,
                episode_type: c.episode_type,
                start_paragraph: c.start_paragraph,
                end_paragraph: c.end_paragraph,
                xml: c.xml,
            })
            .collect();

        Ok(ToolOutput::new(DreamReadCompartmentsOutput {
            compartments,
        }))
    }
}

#[derive(Clone)]
struct DreamReadParagraphsTool {
    db: Db,
    session_id: Arc<str>,
}

#[derive(Clone, Deserialize, JsonSchema)]
struct DreamReadParagraphsArgs {
    /// Paragraph numbers or ranges (e.g. `"1-10"`).
    paragraphs: ParagraphSpec,
}

#[derive(Serialize)]
struct DreamParagraphDto {
    seq: i64,
    role: String,
    content: String,
}

#[derive(Serialize)]
struct DreamReadParagraphsOutput {
    paragraphs: Vec<DreamParagraphDto>,
}

#[async_trait::async_trait]
impl TypedTool for DreamReadParagraphsTool {
    type Arguments = DreamReadParagraphsArgs;
    type Output = DreamReadParagraphsOutput;

    fn name(&self) -> &'static str {
        "dream_read_paragraphs"
    }

    fn description(&self) -> &'static str {
        "Read verbatim session paragraphs by number or range from SQLite to verify a candidate fact."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let seqs = parse_paragraph_spec(&args.paragraphs)?;
        let paragraphs = self
            .db
            .load_paragraphs_by_seqs(&self.session_id, &seqs)?
            .into_iter()
            .map(|p| DreamParagraphDto {
                seq: p.seq,
                role: p.role,
                content: p.content,
            })
            .collect();

        Ok(ToolOutput::new(DreamReadParagraphsOutput { paragraphs }))
    }
}

#[derive(Clone)]
struct DreamResolveFactTool {
    db: Db,
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum FactDecision {
    Promoted,
    Rejected,
}

#[derive(Clone, Deserialize, JsonSchema)]
struct DreamResolveFactArgs {
    fact_id: i64,
    decision: FactDecision,
    /// Required when `decision` is `promoted`: the id returned by `ctx_memory`.
    #[serde(default)]
    promoted_memory_id: Option<i64>,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Serialize)]
struct DreamResolveOutput {
    id: i64,
    updated: bool,
}

#[async_trait::async_trait]
impl TypedTool for DreamResolveFactTool {
    type Arguments = DreamResolveFactArgs;
    type Output = DreamResolveOutput;

    fn name(&self) -> &'static str {
        "dream_resolve_fact"
    }

    fn description(&self) -> &'static str {
        "Mark a pending session_fact as `promoted` (with `promoted_memory_id`) or `rejected`."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let status = match args.decision {
            FactDecision::Promoted => "promoted",
            FactDecision::Rejected => "rejected",
        };
        let updated = self.db.resolve_fact(
            args.fact_id,
            status,
            args.promoted_memory_id,
            args.note.as_deref(),
        )?;
        Ok(ToolOutput::new(DreamResolveOutput {
            id: args.fact_id,
            updated,
        }))
    }
}

#[derive(Clone)]
struct DreamResolveStaleTool {
    db: Db,
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum StaleDecision {
    Resolved,
    Dismissed,
}

#[derive(Clone, Deserialize, JsonSchema)]
struct DreamResolveStaleArgs {
    signal_id: i64,
    decision: StaleDecision,
}

#[async_trait::async_trait]
impl TypedTool for DreamResolveStaleTool {
    type Arguments = DreamResolveStaleArgs;
    type Output = DreamResolveOutput;

    fn name(&self) -> &'static str {
        "dream_resolve_stale"
    }

    fn description(&self) -> &'static str {
        "Mark a pending memory_stale_signal as `resolved` (after updating/deleting the stale memory) or `dismissed`."
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let status = match args.decision {
            StaleDecision::Resolved => "resolved",
            StaleDecision::Dismissed => "dismissed",
        };
        let updated = self.db.resolve_stale_signal(args.signal_id, status)?;
        Ok(ToolOutput::new(DreamResolveOutput {
            id: args.signal_id,
            updated,
        }))
    }
}

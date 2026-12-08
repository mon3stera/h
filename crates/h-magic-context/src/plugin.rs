//! `MagicContextPlugin`: the chorda plugin bundling SQLite memory, paragraph
//! control, async compartment compaction, and background Dreamer verification.

use std::{env, sync::Arc};

use chorda::{Ctx, Dependency, Plugin, ServiceKey};
use h_core::{
    command::Command,
    model::LlmService,
    pipeline::{
        AgentCompact, AgentPluginCommand, AgentSessionBound, AgentSessionClosed, AgentTurnFinished,
        AgentTurnStarted, ContextProjectorService,
    },
    plugin::PromptSink,
    tool::ToolSink,
};

use crate::{
    compactor::AsyncCompactor,
    config::MagicContextConfig,
    db::Db,
    dreamer::DreamerRunner,
    recall::RecallEngine,
    scope::resolve_scope_path,
    session_state::{SessionRuntime, SessionRuntimeService},
    tools::{
        CtxDeletePresenter, CtxDeleteTool, CtxExpandPresenter, CtxExpandTool, CtxMemoryPresenter,
        CtxMemoryTool, CtxReducePresenter, CtxReduceTool, CtxSearchPresenter, CtxSearchTool,
    },
};

pub const MEMORY_POLICY_PROMPT: &str = "\
<memory_policy>
Persistent memories are stored in SQLite across five categories:
- `ARCHITECTURE`, `CONSTRAINTS`, `CONVENTIONS`, `ENVIRONMENT`: scoped to the current project directory.
- `PREFERENCES`: shared globally across all projects.

Auto-injected `<project_memories>` lists only `id`, `category`, and `summary` (capped at 4,000 tokens) and is refreshed at session startup and compartment replacement. Use `ctx_search(id=...)` to read the full `content` of any listed memory, or `ctx_search(keywords=...)` to search both active and archived memories (recalled archived memories are automatically restored).

Mandatory rule before calling `ctx_memory`:
1. ALWAYS call `ctx_search(...)` first to inspect similar or potentially conflicting memories.
2. If an existing memory covers the topic or is now contradicted/outdated, update it (`method=\"update\"`, passing its `id`) or delete it (`ctx_delete(id=...)`) instead of creating duplicates.
3. Only persist durable facts, decisions, constraints, conventions, environment details, or user preferences — never transient task progress or secrets.
</memory_policy>";

pub const PARAGRAPH_POLICY_PROMPT: &str = "\
<paragraph_control>
Every conversation message (user prompts, assistant replies, tool calls, and tool outputs) carries a session-local monotonic paragraph number formatted as `§N§` (for tool outputs, `[call §M§ / result §N§]`). All original paragraphs are persisted in SQLite.

- Call `ctx_reduce` with paragraph numbers or ranges (e.g. `\"1, 2, 4-10\"`) whenever earlier exploration, verbose logs, failed attempts, or superseded tool outputs do not need to be summarized. Reduced paragraphs are omitted directly from the Organizer's compaction input (without mutating the current live context), keeping future Compartments clean while preserving prompt cache.
- Call `ctx_expand` with paragraph numbers or ranges (e.g. `\"1\"` or `\"4-10\"`) whenever you need the verbatim original content of any reduced or compacted paragraph.
- Do not prefix your own replies with `§N§`; numbers are assigned automatically.
</paragraph_control>";

/// Chorda service exposing the resolved project `scope_path`.
#[derive(Clone, Debug)]
pub struct ScopePath(pub String);

#[derive(Clone, Default)]
pub struct MagicContextPlugin {
    config: MagicContextConfig,
}

impl MagicContextPlugin {
    pub fn new(config: MagicContextConfig) -> Self {
        Self { config }
    }
}

#[chorda::async_trait]
impl Plugin for MagicContextPlugin {
    fn name(&self) -> &str {
        "h-magic-context"
    }

    fn inject(&self) -> Vec<Dependency> {
        vec![
            ServiceKey::of::<ToolSink>().into(),
            ServiceKey::of::<PromptSink>().into(),
            Dependency::soft(ServiceKey::of::<LlmService>()),
        ]
    }

    fn provides(&self) -> Vec<ServiceKey> {
        vec![
            ServiceKey::of::<Db>(),
            ServiceKey::of::<RecallEngine>(),
            ServiceKey::of::<ScopePath>(),
            ServiceKey::of::<SessionRuntimeService>(),
            ServiceKey::of::<ContextProjectorService>(),
        ]
    }

    async fn apply(&self, ctx: Ctx) -> anyhow::Result<()> {
        let (Some(tools), Some(prompts)) = (ctx.get::<ToolSink>(), ctx.get::<PromptSink>()) else {
            anyhow::bail!("h-magic-context needs the tool sink and prompt sink services");
        };

        let cwd = env::current_dir()?;
        let scope_path = resolve_scope_path(&cwd)?;
        let db = Db::open(self.config.memory.resolved_db_path())?;
        let recall = RecallEngine::new(db.clone(), self.config.memory.clone())?;
        let runtime = Arc::new(SessionRuntime::new(
            db.clone(),
            recall.clone(),
            self.config.clone(),
            scope_path.clone(),
        )?);

        // Static policies live in PromptSink (cache-stable). The dynamic
        // `<project_memories>` block is injected by `SessionRuntime::project`
        // right after the static system messages and refreshed at startup and
        // compartment swap-in.
        prompts.push(MEMORY_POLICY_PROMPT);
        prompts.push(PARAGRAPH_POLICY_PROMPT);

        // Register memory & paragraph control tools.
        tools.push_with_presenter(
            CtxMemoryTool::new(recall.clone(), scope_path.clone()),
            CtxMemoryPresenter,
        );
        tools.push_with_presenter(
            CtxSearchTool::new(recall.clone(), scope_path.clone()),
            CtxSearchPresenter,
        );
        tools.push_deferred_with_presenter(
            CtxDeleteTool::new(recall.clone()),
            CtxDeletePresenter,
            "Permanently delete an obsolete or incorrect memory entry by id.",
        );
        tools.push_with_presenter(CtxReduceTool::new(Arc::clone(&runtime)), CtxReducePresenter);
        tools.push_with_presenter(CtxExpandTool::new(Arc::clone(&runtime)), CtxExpandPresenter);

        // Wire async 65% -> 80% Compartment compaction and Dreamer triggers
        // whenever LlmService is available in the kernel.
        let compactor = ctx.get::<LlmService>().map(|llm| {
            let compactor = Arc::new(AsyncCompactor::new(
                Arc::clone(&runtime),
                (*llm).clone(),
                ctx.clone(),
            ));
            let middleware_compactor = Arc::clone(&compactor);
            ctx.middleware::<AgentCompact, _, _>(move |input, _next| {
                let compactor = Arc::clone(&middleware_compactor);
                async move { compactor.handle_compact(input).await }
            });

            // Dreamer: manual `/dream`, startup sweep of leftover idle
            // sessions, and periodic in-process idle check.
            let dreamer = Arc::new(
                DreamerRunner::new(
                    db.clone(),
                    recall.clone(),
                    (*llm).clone(),
                    self.config.memory.dreamer.clone(),
                )
                .with_ctx(ctx.clone()),
            );

            let cmd_dreamer = Arc::clone(&dreamer);
            let cmd_scope = scope_path.clone();
            let cmd_ctx = ctx.clone();
            ctx.middleware::<AgentPluginCommand, _, _>(move |input, next| {
                let dreamer = Arc::clone(&cmd_dreamer);
                let scope = cmd_scope.clone();
                let cmd_ctx = cmd_ctx.clone();
                async move {
                    if input.command == Command::Dream {
                        let report = dreamer.dream_session(&input.session_id, &scope).await?;
                        if report.skipped_reason.is_some()
                            && let Some(view_events) =
                                cmd_ctx.get::<h_core::loop_plugin::ViewEvents>()
                        {
                            view_events.broadcast(h_core::event::AgentViewEvent::Notice(format!(
                                "Dreaming skipped: {}",
                                report.summary
                            )));
                        }
                        Ok(true)
                    } else {
                        next.run(input).await
                    }
                }
            });

            // Startup sweep of non-running sessions idle past threshold.
            let startup_dreamer = Arc::clone(&dreamer);
            ctx.spawn(async move {
                if let Err(error) = startup_dreamer.sweep_idle_sessions(true).await {
                    tracing::warn!(
                        event = "magic_context.dreamer.startup_sweep_failed",
                        error = error.to_string(),
                    );
                }
            });

            // Periodic in-process idle watcher (checks every 60s).
            let idle_dreamer = Arc::clone(&dreamer);
            ctx.spawn(async move {
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                ticker.tick().await; // skip immediate tick (handled by startup sweep)
                loop {
                    ticker.tick().await;
                    if let Err(error) = idle_dreamer.sweep_idle_sessions(true).await {
                        tracing::warn!(
                            event = "magic_context.dreamer.idle_sweep_failed",
                            error = error.to_string(),
                        );
                    }
                }
            });

            compactor
        });

        // Subscribe to agent lifecycle events so session binding and SQLite
        // activity tracking stay in sync automatically.
        {
            let runtime = Arc::clone(&runtime);
            let compactor = compactor.clone();
            ctx.on::<AgentSessionBound, _, _>(move |event| {
                let runtime = Arc::clone(&runtime);
                let compactor = compactor.clone();
                let session_id = event.0.session_id.clone();
                async move {
                    if let Some(c) = compactor {
                        c.reset_for_session(&session_id).await;
                    }
                    if let Err(error) = runtime.bind_session(&session_id) {
                        tracing::warn!(
                            event = "magic_context.session_bind.failed",
                            session_id,
                            error = error.to_string(),
                        );
                    }
                }
            });
        }
        {
            let db = db.clone();
            let scope = scope_path.clone();
            ctx.on::<AgentTurnStarted, _, _>(move |event| {
                let db = db.clone();
                let scope = scope.clone();
                let session_id = event.0.session_id.clone();
                async move {
                    let _ = db.upsert_session(&session_id, &scope, "running", true);
                }
            });
        }
        {
            let db = db.clone();
            let scope = scope_path.clone();
            ctx.on::<AgentTurnFinished, _, _>(move |event| {
                let db = db.clone();
                let scope = scope.clone();
                let session_id = event.0.session_id.clone();
                async move {
                    let _ = db.upsert_session(&session_id, &scope, "idle", true);
                }
            });
        }
        {
            let db = db.clone();
            let scope = scope_path.clone();
            ctx.on::<AgentSessionClosed, _, _>(move |event| {
                let db = db.clone();
                let scope = scope.clone();
                let session_id = event.0.session_id.clone();
                async move {
                    let _ = db.upsert_session(&session_id, &scope, "stopped", false);
                }
            });
        }

        ctx.provide(Arc::new(db)).await;
        ctx.provide(Arc::new(recall)).await;
        ctx.provide(Arc::new(ScopePath(scope_path))).await;
        ctx.provide(Arc::new(SessionRuntimeService(Arc::clone(&runtime))))
            .await;
        ctx.provide(Arc::new(ContextProjectorService(runtime)))
            .await;

        Ok(())
    }
}

//! `MagicContextPlugin`: the chorda plugin bundling SQLite memory, paragraph
//! control, async compartment compaction, and background Dreamer verification.

use std::{env, sync::Arc};

use chorda::{Ctx, Dependency, Plugin, ServiceKey};
use chrono::Utc;
use h_core::{plugin::PromptSink, tool::ToolSink};

use crate::{
    config::MagicContextConfig,
    db::Db,
    recall::RecallEngine,
    scope::resolve_scope_path,
    tools::{
        CtxDeletePresenter, CtxDeleteTool, CtxMemoryPresenter, CtxMemoryTool, CtxSearchPresenter,
        CtxSearchTool,
    },
};

pub const MEMORY_POLICY_PROMPT: &str = "\
<memory_policy>
Persistent memories are stored in SQLite across five categories:
- `ARCHITECTURE`, `CONSTRAINTS`, `CONVENTIONS`, `ENVIRONMENT`: scoped to the current project directory.
- `PREFERENCES`: shared globally across all projects.

Auto-injected `<project_memories>` lists only `id`, `category`, and `summary` (capped at 4,000 tokens). Use `ctx_search(id=...)` to read the full `content` of any listed memory, or `ctx_search(keywords=...)` to search both active and archived memories (recalled archived memories are automatically restored).

Mandatory rule before calling `ctx_memory`:
1. ALWAYS call `ctx_search(...)` first to inspect similar or potentially conflicting memories.
2. If an existing memory covers the topic or is now contradicted/outdated, update it (`method=\"update\"`, passing its `id`) or delete it (`ctx_delete(id=...)`) instead of creating duplicates.
3. Only persist durable facts, decisions, constraints, conventions, environment details, or user preferences — never transient task progress or secrets.
</memory_policy>";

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
        ]
    }

    fn provides(&self) -> Vec<ServiceKey> {
        vec![
            ServiceKey::of::<Db>(),
            ServiceKey::of::<RecallEngine>(),
            ServiceKey::of::<ScopePath>(),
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

        // Contribute memory usage policy + startup `<project_memories>` snapshot.
        prompts.push(MEMORY_POLICY_PROMPT);
        let injected = recall.build_injected_memories(&scope_path, Utc::now())?;
        if !injected.xml.is_empty() {
            prompts.push(injected.xml);
        }

        // Register memory tools.
        tools.push_with_presenter(
            CtxMemoryTool::new(recall.clone(), scope_path.clone()),
            CtxMemoryPresenter,
        );
        tools.push_with_presenter(
            CtxSearchTool::new(recall.clone(), scope_path.clone()),
            CtxSearchPresenter,
        );
        tools.push_with_presenter(CtxDeleteTool::new(recall.clone()), CtxDeletePresenter);

        ctx.provide(Arc::new(db)).await;
        ctx.provide(Arc::new(recall)).await;
        ctx.provide(Arc::new(ScopePath(scope_path))).await;

        Ok(())
    }
}

//! `MagicContextPlugin`: the chorda plugin bundling SQLite memory, paragraph
//! control, async compartment compaction, and background Dreamer verification.

use std::{env, sync::Arc};

use chorda::{Ctx, Dependency, Plugin, ServiceKey};
use h_core::{plugin::PromptSink, tool::ToolSink};

use crate::{config::MagicContextConfig, db::Db, recall::RecallEngine, scope::resolve_scope_path};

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
        let cwd = env::current_dir()?;
        let scope_path = resolve_scope_path(&cwd)?;
        let db = Db::open(self.config.memory.resolved_db_path())?;
        let recall = RecallEngine::new(db.clone(), self.config.memory.clone())?;

        ctx.provide(Arc::new(db)).await;
        ctx.provide(Arc::new(recall)).await;
        ctx.provide(Arc::new(ScopePath(scope_path))).await;

        Ok(())
    }
}

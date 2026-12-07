//! Memory as a chorda plugin.
//!
//! [`MemoryPlugin`] discovers the memory store, provides it as a service,
//! contributes the memory tools (read, search, write) to the [`ToolSink`],
//! and contributes the memory snapshot content as a system-prompt fragment
//! to the [`PromptSink`].

use std::sync::Arc;

use chorda::{Ctx, Dependency, Plugin, ServiceKey};
use h_core::{plugin::PromptSink, tool::ToolSink};

use crate::{
    Store,
    tool::{ReadPresenter, ReadTool, SearchPresenter, SearchTool, WritePresenter, WriteTool},
};

/// The memory store, its tools, and its system-prompt contribution.
pub struct MemoryPlugin;

#[chorda::async_trait]
impl Plugin for MemoryPlugin {
    fn name(&self) -> &str {
        "memory"
    }

    fn inject(&self) -> Vec<Dependency> {
        vec![
            ServiceKey::of::<ToolSink>().into(),
            ServiceKey::of::<PromptSink>().into(),
        ]
    }

    fn provides(&self) -> Vec<ServiceKey> {
        vec![ServiceKey::of::<Store>()]
    }

    async fn apply(&self, ctx: Ctx) -> anyhow::Result<()> {
        let (Some(sink), Some(prompts)) = (ctx.get::<ToolSink>(), ctx.get::<PromptSink>()) else {
            anyhow::bail!("memory needs the tool sink and prompt sink services");
        };

        let store = Store::discover().await?;

        ctx.provide(Arc::new(store.clone())).await;

        let snapshot = store.snapshot().await?;

        prompts.push(snapshot.content);

        sink.push_with_presenter(ReadTool::new(store.clone()), ReadPresenter);
        sink.push_with_presenter(SearchTool::new(store.clone()), SearchPresenter);
        sink.push_with_presenter(WriteTool::new(store), WritePresenter);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chorda::Kernel;

    #[tokio::test]
    async fn memory_plugin_reports_a_missing_tool_sink() {
        let kernel = Kernel::new();
        let root = kernel.root_ctx();

        let fiber = root.register(MemoryPlugin);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        assert_eq!(
            fiber.state(),
            chorda::State::Pending,
            "without the sink the plugin stays pending"
        );

        kernel.dispose().await;

        let error = fiber
            .wait_ready()
            .await
            .expect_err("a disposed fiber must not become ready");

        assert!(error.to_string().contains("disposed"));
    }
}

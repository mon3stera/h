//! Memory as a nodus plugin.
//!
//! [`MemoryPlugin`] discovers the memory store, provides it as a service, and
//! contributes the memory tools (read, search, write) to the [`ToolSink`].

use std::sync::Arc;

use h_core::tool::ToolSink;
use nodus::{Ctx, Plugin, ServiceKey};

use crate::{
    Store,
    tool::{ReadPresenter, ReadTool, SearchPresenter, SearchTool, WritePresenter, WriteTool},
};

/// The memory store and its tools, contributed through the tool sink.
pub struct MemoryPlugin;

#[nodus::async_trait]
impl Plugin for MemoryPlugin {
    fn name(&self) -> &str {
        "memory"
    }

    fn inject(&self) -> Vec<ServiceKey> {
        vec![ServiceKey::of::<ToolSink>()]
    }

    async fn apply(&self, ctx: Ctx) -> anyhow::Result<()> {
        let Some(sink) = ctx.get::<ToolSink>() else {
            anyhow::bail!("the tool sink service is missing");
        };

        let store = Store::discover().await?;

        ctx.provide(Arc::new(store.clone())).await;

        sink.push_with_presenter(ReadTool::new(store.clone()), ReadPresenter);
        sink.push_with_presenter(SearchTool::new(store.clone()), SearchPresenter);
        sink.push_with_presenter(WriteTool::new(store), WritePresenter);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nodus::Kernel;

    #[tokio::test]
    async fn memory_plugin_reports_a_missing_tool_sink() {
        let kernel = Kernel::new();
        let root = kernel.root_ctx();

        let fiber = root.register(MemoryPlugin);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        assert_eq!(
            fiber.state(),
            nodus::State::Pending,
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

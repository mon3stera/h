//! Chorda plugin wiring: MCP servers as a plugin with a fiber-managed
//! lifecycle.
//!
//! [`McpPlugin`] injects the MCP [`Config`] and a [`ToolSink`], starts every
//! enabled server, and contributes its namespaced tools to the sink. Each
//! started connection registers a close effect, so disposal — cascade,
//! failure, or process exit — shuts the servers down in last-in-first-out
//! order without the host holding any handles.

use anyhow::Context as _;
use chorda::{Ctx, Dependency, Plugin, ServiceKey};
use h_core::tool::ToolSink;

use crate::{Config, runtime::Connection};

pub struct McpPlugin;

#[chorda::async_trait]
impl Plugin for McpPlugin {
    fn name(&self) -> &str {
        "mcp"
    }

    fn inject(&self) -> Vec<Dependency> {
        vec![
            ServiceKey::of::<Config>().into(),
            ServiceKey::of::<ToolSink>().into(),
        ]
    }

    async fn apply(&self, ctx: Ctx) -> anyhow::Result<()> {
        let Some(config) = ctx.get::<Config>() else {
            anyhow::bail!("the MCP configuration service is missing");
        };

        let Some(sink) = ctx.get::<ToolSink>() else {
            anyhow::bail!("the tool sink service is missing");
        };

        config.validate().context("invalid MCP configuration")?;

        let mut tool_count = 0usize;

        for (id, server) in config.servers() {
            if !server.enabled() {
                tracing::debug!(event = "mcp.server.skipped", server_id = id);
                continue;
            }

            let connection = Connection::start(id, server).await?;

            // Effects drain last-in-first-out, so the newest server closes
            // first on disposal.
            let close_id = connection.id.clone();
            let client = connection.client.clone();

            ctx.effect(async move {
                crate::runtime::close_client(&close_id, &client).await;
            });

            for tool in &connection.tools {
                sink.push_boxed(Box::new(crate::runtime::Tool::new(&connection, tool)?));
                tool_count += 1;
            }
        }

        tracing::info!(event = "mcp.plugin.ready", tool_count);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chorda::Kernel;
    use h_core::tool::ToolSink;

    async fn kernel_with(config: Config) -> (Kernel, ToolSink) {
        let kernel = Kernel::new();
        let root = kernel.root_ctx();
        let sink = ToolSink::new();

        root.provide(std::sync::Arc::new(config)).await;
        root.provide(std::sync::Arc::new(sink.clone())).await;

        (kernel, sink)
    }

    #[tokio::test]
    async fn disabled_servers_contribute_no_tools() {
        let config = serde_json::from_value::<Config>(serde_json::json!({
            "servers": {
                "disabled": {
                    "command": "/definitely/missing/mcp-server",
                    "enabled": false
                }
            }
        }))
        .unwrap();

        let (kernel, sink) = kernel_with(config).await;
        let root = kernel.root_ctx();

        root.register(McpPlugin)
            .wait_ready()
            .await
            .expect("no server to start");

        assert!(sink.take().is_empty());

        kernel.dispose().await;
    }

    #[tokio::test]
    async fn a_missing_server_fails_the_plugin_and_disposal_stays_clean() {
        let config = serde_json::from_value::<Config>(serde_json::json!({
            "servers": {
                "missing": {
                    "command": "/definitely/missing/mcp-server"
                }
            }
        }))
        .unwrap();

        let (kernel, sink) = kernel_with(config).await;
        let root = kernel.root_ctx();

        let error = root
            .register(McpPlugin)
            .wait_ready()
            .await
            .expect_err("a missing executable must fail setup");

        assert!(error.to_string().contains("missing"));

        sink.take();
        kernel.dispose().await;
    }

    #[tokio::test]
    async fn a_plugin_without_its_injections_stays_pending() {
        let kernel = Kernel::new();
        let root = kernel.root_ctx();

        let fiber = root.register(McpPlugin);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        assert_eq!(fiber.state(), chorda::State::Pending, "injections missing");

        kernel.dispose().await;
    }
}

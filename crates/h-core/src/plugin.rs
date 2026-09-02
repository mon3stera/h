//! Built-in h tools as a chorda plugin.
//!
//! [`CoreToolsPlugin`] registers the workspace tools the agent ships with —
//! ask, read, write, edit, fetch, grep, bash — into the [`ToolSink`] service.
//! It is the pluginized form of `Agent::with_internal_tools`; both share
//! [`push_core_tools`], so the tool set is named in exactly one place.

use crate::interaction::Bridge;
use crate::tool::{
    AskPresenter, AskTool, BashPresenter, BashTool, EditPresenter, EditTool, FetchPresenter,
    FetchTool, FileBufferStore, GrepPresenter, GrepTool, ReadFilePresenter, ReadFileTool, ToolSink,
    WriteFilePresenter, WriteFileTool,
};
use chorda::{Ctx, Dependency, Plugin, ServiceKey};
use std::sync::{Arc, Mutex};

/// An ordered collection of system-prompt fragments contributed by plugins.
/// The session bootstrap composes them into one system message, in
/// contribution order. Cloneable, so every plugin holds its own handle.
#[derive(Clone, Default)]
pub struct PromptSink {
    fragments: Arc<Mutex<Vec<String>>>,
}

impl PromptSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, fragment: impl Into<String>) {
        self.fragments
            .lock()
            .expect("prompt sink lock poisoned")
            .push(fragment.into());
    }

    /// Drains the collected fragments. Later pushes start a fresh batch.
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.fragments.lock().expect("prompt sink lock poisoned"))
    }

    pub fn is_empty(&self) -> bool {
        self.fragments
            .lock()
            .expect("prompt sink lock poisoned")
            .is_empty()
    }
}

/// The built-in workspace tools, contributed through the tool sink.
pub struct CoreToolsPlugin;

#[chorda::async_trait]
impl Plugin for CoreToolsPlugin {
    fn name(&self) -> &str {
        "h-tools"
    }

    fn inject(&self) -> Vec<Dependency> {
        vec![
            ServiceKey::of::<ToolSink>().into(),
            ServiceKey::of::<Bridge>().into(),
        ]
    }

    async fn apply(&self, ctx: Ctx) -> anyhow::Result<()> {
        let (Some(sink), Some(bridge)) = (ctx.get::<ToolSink>(), ctx.get::<Bridge>()) else {
            anyhow::bail!("core tools need the tool sink and bridge services");
        };

        push_core_tools(&sink, (*bridge).clone())?;

        Ok(())
    }
}

/// Pushes the built-in tool set into `sink`. The single place those tools are
/// named; [`CoreToolsPlugin`] and `Agent::with_internal_tools` both use it.
pub fn push_core_tools(sink: &ToolSink, bridge: Bridge) -> anyhow::Result<()> {
    let file_buffers = FileBufferStore::default();

    sink.push_with_presenter(AskTool::new(bridge), AskPresenter);
    sink.push_with_presenter(ReadFileTool::new(file_buffers.clone()), ReadFilePresenter);
    sink.push_with_presenter(WriteFileTool::new(file_buffers), WriteFilePresenter);
    sink.push_with_presenter(FetchTool::new()?, FetchPresenter);
    sink.push_with_presenter(GrepTool, GrepPresenter);
    sink.push_with_presenter(EditTool, EditPresenter);
    sink.push_with_presenter(BashTool::new(), BashPresenter);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_sink_preserves_contribution_order() {
        let prompts = PromptSink::new();

        prompts.push("first");
        prompts.push("second".to_owned());

        let batch = prompts.take();

        assert_eq!(batch, ["first".to_owned(), "second".to_owned()]);
        assert!(prompts.is_empty(), "take drains the sink");

        prompts.push("fresh batch");

        assert_eq!(prompts.take(), ["fresh batch".to_owned()]);
    }
}

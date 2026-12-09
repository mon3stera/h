//! Built-in tools and startup system-prompt sources as chorda plugins.
//!
//! [`CoreToolsPlugin`] registers the workspace tools the agent ships with —
//! ask, read, write, edit, fetch, grep, bash — into the [`ToolSink`] service.
//! [`push_core_tools`] is the single place that names the built-in tool set.
//!
//! Startup system prompts enter the session through [`PromptSink`] using
//! ordered [`PromptSlot`] buckets so concurrent plugin startup always produces
//! a deterministic system-message prefix (preserving prompt-cache hits):
//! [`HarnessPromptPlugin`], [`InstructionsPlugin`], [`SkillsPlugin`], and
//! [`WorkspacePlugin`], alongside external plugins such as memory.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chorda::{Ctx, Dependency, Plugin, ServiceKey};

use crate::context::{
    built_in_workspace_info, load_global_prompts, render_harness_prompt, render_workspace_info,
};
use crate::interaction::Bridge;
use crate::skill::Registry as SkillRegistry;
use crate::tool::{
    AskPresenter, AskTool, BashPresenter, BashTool, DisplayImagePresenter, DisplayImageTool,
    EditPresenter, EditTool, FetchPresenter, FetchTool, FileBufferStore, GrepPresenter, GrepTool,
    ReadFilePresenter, ReadFileTool, ToolSink, WriteFilePresenter, WriteFileTool,
};

/// Ordered buckets for startup system-prompt contributions.
///
/// Plugins start concurrently under chorda, so their contributions may arrive
/// in any order. Tagging each contribution with a slot guarantees a stable
/// message order — keeping prompt-cache prefixes identical across runs:
///
/// 1. [`PromptSlot::Harness`] — built-in harness guidance and tool rules
/// 2. [`PromptSlot::Instructions`] — user/project `AGENTS.md` / `CLAUDE.md`
/// 3. [`PromptSlot::Skills`] — discovered `SKILL.md` metadata catalog
/// 4. [`PromptSlot::Plugins`] — general plugin contributions (e.g., memory)
/// 5. [`PromptSlot::Workspace`] — volatile workspace snapshot (cwd, date, git)
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PromptSlot {
    Harness,
    Instructions,
    Skills,
    Plugins,
    Workspace,
}

#[derive(Default)]
struct PromptSinkState {
    next_seq: usize,
    entries: Vec<(PromptSlot, usize, String)>,
}

/// An ordered collection of system-prompt fragments contributed by plugins.
///
/// General plugins call [`PromptSink::push`] (landing in
/// [`PromptSlot::Plugins`]); built-in prompt plugins target their specific
/// [`PromptSlot`] via [`PromptSink::push_slot`]. [`PromptSink::compose`]
/// drains the sink and produces one system message per populated slot in
/// canonical slot order, preserving arrival order within each slot.
#[derive(Clone, Default)]
pub struct PromptSink {
    state: Arc<Mutex<PromptSinkState>>,
}

impl PromptSink {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a fragment to [`PromptSlot::Plugins`]. Empty or
    /// whitespace-only fragments are ignored.
    pub fn push(&self, fragment: impl Into<String>) {
        self.push_slot(PromptSlot::Plugins, fragment);
    }

    /// Appends a fragment to a specific [`PromptSlot`]. Empty or
    /// whitespace-only fragments are ignored.
    pub fn push_slot(&self, slot: PromptSlot, fragment: impl Into<String>) {
        let fragment = fragment.into();
        if fragment.trim().is_empty() {
            return;
        }

        let mut state = self.state.lock().expect("prompt sink lock poisoned");
        let seq = state.next_seq;
        state.next_seq += 1;
        state.entries.push((slot, seq, fragment));
    }

    /// Drains all fragments in `(slot, arrival)` order.
    pub fn take(&self) -> Vec<String> {
        let mut entries = {
            let mut state = self.state.lock().expect("prompt sink lock poisoned");
            std::mem::take(&mut state.entries)
        };
        entries.sort_by_key(|(slot, seq, _)| (*slot, *seq));
        entries.into_iter().map(|(_, _, text)| text).collect()
    }

    /// Drains the sink and produces one system message per populated
    /// [`PromptSlot`] in canonical slot order, joining multiple fragments in
    /// the same slot with `"\n\n"`.
    pub fn compose(&self) -> Vec<String> {
        let mut entries = {
            let mut state = self.state.lock().expect("prompt sink lock poisoned");
            std::mem::take(&mut state.entries)
        };
        entries.sort_by_key(|(slot, seq, _)| (*slot, *seq));

        let mut messages = Vec::new();
        let mut current_slot: Option<PromptSlot> = None;
        let mut bucket: Vec<String> = Vec::new();

        for (slot, _, text) in entries {
            if current_slot != Some(slot) {
                if !bucket.is_empty() {
                    messages.push(std::mem::take(&mut bucket).join("\n\n"));
                }
                current_slot = Some(slot);
            }
            bucket.push(text);
        }

        if !bucket.is_empty() {
            messages.push(bucket.join("\n\n"));
        }

        messages
    }

    pub fn is_empty(&self) -> bool {
        self.state
            .lock()
            .expect("prompt sink lock poisoned")
            .entries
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

/// Pushes the built-in tool set into `sink` — the single place those tools are
/// named. Used by [`CoreToolsPlugin`] and by test harnesses.
pub fn push_core_tools(sink: &ToolSink, bridge: Bridge) -> anyhow::Result<()> {
    let file_buffers = FileBufferStore::default();

    sink.push_with_presenter(AskTool::new(bridge), AskPresenter);
    sink.push_with_presenter(ReadFileTool::new(file_buffers.clone()), ReadFilePresenter);
    sink.push_with_presenter(WriteFileTool::new(file_buffers), WriteFilePresenter);
    sink.push_deferred_with_presenter(
        FetchTool::new()?,
        FetchPresenter,
        "Fetch a web page by URL and extract readable text.",
    );
    sink.push_with_presenter(GrepTool, GrepPresenter);
    sink.push_with_presenter(EditTool, EditPresenter);
    sink.push_with_presenter(BashTool::new(), BashPresenter);
    sink.push_deferred_with_presenter(
        DisplayImageTool,
        DisplayImagePresenter,
        "Display a local image file (PNG/JPEG/WebP/GIF) inline in the terminal.",
    );

    Ok(())
}

/// Contributes the built-in harness prompt (tool rules, command availability,
/// and subagent invocation path) into [`PromptSlot::Harness`].
pub struct HarnessPromptPlugin {
    executable: PathBuf,
}

impl HarnessPromptPlugin {
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
        }
    }

    pub fn current_exe() -> anyhow::Result<Self> {
        Ok(Self::new(std::env::current_exe()?))
    }
}

#[chorda::async_trait]
impl Plugin for HarnessPromptPlugin {
    fn name(&self) -> &str {
        "h-prompt-harness"
    }

    fn inject(&self) -> Vec<Dependency> {
        vec![ServiceKey::of::<PromptSink>().into()]
    }

    async fn apply(&self, ctx: Ctx) -> anyhow::Result<()> {
        let Some(prompts) = ctx.get::<PromptSink>() else {
            anyhow::bail!("harness prompt plugin needs the prompt sink service");
        };

        prompts.push_slot(PromptSlot::Harness, render_harness_prompt(&self.executable));

        Ok(())
    }
}

/// Loads user and project instruction files (`.h/AGENTS.md`,
/// `~/.claude/CLAUDE.md`, `~/.h/AGENTS.md`) into [`PromptSlot::Instructions`].
pub struct InstructionsPlugin;

#[chorda::async_trait]
impl Plugin for InstructionsPlugin {
    fn name(&self) -> &str {
        "h-prompt-instructions"
    }

    fn inject(&self) -> Vec<Dependency> {
        vec![ServiceKey::of::<PromptSink>().into()]
    }

    async fn apply(&self, ctx: Ctx) -> anyhow::Result<()> {
        let Some(prompts) = ctx.get::<PromptSink>() else {
            anyhow::bail!("instructions plugin needs the prompt sink service");
        };

        if let Some(instructions) = load_global_prompts().await? {
            prompts.push_slot(PromptSlot::Instructions, instructions);
        }

        Ok(())
    }
}

/// Discovers local `SKILL.md` packages and contributes their metadata catalog
/// into [`PromptSlot::Skills`].
pub struct SkillsPlugin;

#[chorda::async_trait]
impl Plugin for SkillsPlugin {
    fn name(&self) -> &str {
        "h-prompt-skills"
    }

    fn inject(&self) -> Vec<Dependency> {
        vec![ServiceKey::of::<PromptSink>().into()]
    }

    async fn apply(&self, ctx: Ctx) -> anyhow::Result<()> {
        let Some(prompts) = ctx.get::<PromptSink>() else {
            anyhow::bail!("skills plugin needs the prompt sink service");
        };

        let registry = SkillRegistry::discover().await?;
        if let Some(catalog) = registry.prompt() {
            prompts.push_slot(PromptSlot::Skills, catalog);
        }

        Ok(())
    }
}

/// Collects the current working directory, date, and Git repository summary
/// into [`PromptSlot::Workspace`].
pub struct WorkspacePlugin;

#[chorda::async_trait]
impl Plugin for WorkspacePlugin {
    fn name(&self) -> &str {
        "h-prompt-workspace"
    }

    fn inject(&self) -> Vec<Dependency> {
        vec![ServiceKey::of::<PromptSink>().into()]
    }

    async fn apply(&self, ctx: Ctx) -> anyhow::Result<()> {
        let Some(prompts) = ctx.get::<PromptSink>() else {
            anyhow::bail!("workspace plugin needs the prompt sink service");
        };

        let info = built_in_workspace_info();
        prompts.push_slot(PromptSlot::Workspace, render_workspace_info(info).await);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chorda::Kernel;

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

    #[test]
    fn prompt_sink_composes_slots_in_stable_order_regardless_of_arrival() {
        let prompts = PromptSink::new();

        prompts.push_slot(PromptSlot::Workspace, "workspace");
        prompts.push("memory-1");
        prompts.push_slot(PromptSlot::Skills, "skills");
        prompts.push("   ");
        prompts.push_slot(PromptSlot::Harness, "harness");
        prompts.push("memory-2");
        prompts.push_slot(PromptSlot::Instructions, "instructions");

        assert_eq!(
            prompts.compose(),
            vec![
                "harness".to_owned(),
                "instructions".to_owned(),
                "skills".to_owned(),
                "memory-1\n\nmemory-2".to_owned(),
                "workspace".to_owned(),
            ]
        );
        assert!(prompts.is_empty());
    }

    #[tokio::test]
    async fn harness_prompt_plugin_contributes_to_harness_slot() {
        let kernel = Kernel::new();
        let root = kernel.root_ctx();
        let prompts = PromptSink::new();

        root.provide(Arc::new(prompts.clone())).await;
        prompts.push("memory snapshot");

        let fiber = root.register(HarnessPromptPlugin::new("/opt/h/bin/h"));
        fiber.wait_ready().await.expect("harness plugin starts");

        let messages = prompts.compose();
        assert_eq!(messages.len(), 2);
        assert!(messages[0].contains("You are h, a coding agent."));
        assert!(messages[0].contains("/opt/h/bin/h"));
        assert_eq!(messages[1], "memory snapshot");

        kernel.dispose().await;
    }
}

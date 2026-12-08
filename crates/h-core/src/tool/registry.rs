use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Instant,
};

use super::{
    DefaultPresenter, DynTool, Presentation, Presenter, Summary, ToolCall, ToolCallResult,
    ToolDefinition, ToolProgress, ToolProgressReporter,
};

struct RegisteredTool {
    tool: Arc<dyn DynTool>,
    presenter: Arc<dyn Presenter>,
    deferred: bool,
}

#[derive(Clone)]
struct CatalogEntry {
    tool: Arc<dyn DynTool>,
    presenter: Arc<dyn Presenter>,
    summary: String,
}

/// Shared read-only view of every tool contributed to a [`ToolSink`] (built-in,
/// plugin, and MCP tools). Subagent runtimes use [`Self::subset`] to delegate
/// an arbitrary allowlist of tools to a child agent without re-instantiating
/// them.
#[derive(Clone, Default)]
pub struct ToolCatalog {
    entries: Arc<Mutex<BTreeMap<String, CatalogEntry>>>,
}

impl ToolCatalog {
    fn insert(&self, tool: Arc<dyn DynTool>, presenter: Arc<dyn Presenter>, summary: Option<&str>) {
        let name = tool.name().to_owned();
        let resolved_summary = summary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| first_sentence(tool.description()));
        self.entries
            .lock()
            .expect("tool catalog lock poisoned")
            .insert(
                name,
                CatalogEntry {
                    tool,
                    presenter,
                    summary: resolved_summary,
                },
            );
    }

    /// Lists `(name, summary)` for every registered tool not matching
    /// `denylist` (exact name or trailing `*` prefix pattern such as
    /// `"subagent_*"`).
    pub fn delegatable_catalog(&self, denylist: &[&str]) -> Vec<(String, String)> {
        self.entries
            .lock()
            .expect("tool catalog lock poisoned")
            .iter()
            .filter(|(name, _)| !matches_denylist(name, denylist))
            .map(|(name, entry)| (name.clone(), entry.summary.clone()))
            .collect()
    }

    /// Builds a fresh [`ToolSink`] containing only the requested `names` as
    /// immediately active (non-deferred) tools. Rejects denied or unknown tool
    /// names with a descriptive error.
    pub fn subset(&self, names: &[String], denylist: &[&str]) -> anyhow::Result<ToolSink> {
        let guard = self.entries.lock().expect("tool catalog lock poisoned");
        let sink = ToolSink::new();
        let mut seen = HashSet::new();
        let mut denied = Vec::new();
        let mut unknown = Vec::new();

        for raw in names {
            let name = raw.trim();
            if name.is_empty() || !seen.insert(name.to_owned()) {
                continue;
            }
            if matches_denylist(name, denylist) {
                denied.push(name.to_owned());
                continue;
            }
            if let Some(entry) = guard.get(name) {
                sink.push_shared_with_presenter(
                    Arc::clone(&entry.tool),
                    Arc::clone(&entry.presenter),
                );
            } else {
                unknown.push(name.to_owned());
            }
        }

        if !denied.is_empty() {
            anyhow::bail!(
                "tools cannot be delegated to subagents: {}",
                denied.join(", ")
            );
        }
        if !unknown.is_empty() {
            let available: Vec<&str> = guard
                .keys()
                .map(String::as_str)
                .filter(|n| !matches_denylist(n, denylist))
                .collect();
            anyhow::bail!(
                "unknown tool(s): {}; available delegatable tools: {}",
                unknown.join(", "),
                available.join(", ")
            );
        }

        Ok(sink)
    }
}

fn matches_denylist(name: &str, denylist: &[&str]) -> bool {
    denylist.iter().any(|pattern| {
        if let Some(prefix) = pattern.strip_suffix('*') {
            name.starts_with(prefix)
        } else {
            name == *pattern
        }
    })
}

#[derive(Default)]
struct ExpansionState {
    /// Tools currently exposed to the model (all non-deferred tools + any
    /// expanded deferred tools).
    active: HashSet<String>,
    /// All deferred tool names -> one-line summaries (sorted for stable prompts).
    deferred_catalog: BTreeMap<String, String>,
    /// Newly expanded deferred tool names waiting to be appended to the model
    /// via `Model::define_tools` before the next request.
    pending_model_sync: Vec<String>,
}

/// Result of attempting to expand one or more deferred tools.
#[derive(Debug, Default)]
pub(crate) struct ExpandOutcome {
    pub expanded: Vec<String>,
    pub already_active: Vec<String>,
    pub unknown: Vec<String>,
}

/// Shared handle allowing [`super::ToolExpandTool`] to activate deferred tools
/// stored in the owning [`ToolRegistry`].
#[derive(Clone, Default)]
pub(crate) struct ToolExpansionHandle {
    state: Arc<Mutex<ExpansionState>>,
}

impl ToolExpansionHandle {
    pub(crate) fn expand(&self, names: &[String]) -> ExpandOutcome {
        let mut state = self.state.lock().expect("tool expansion lock poisoned");
        let mut outcome = ExpandOutcome::default();
        let mut seen = HashSet::new();

        for raw in names {
            let name = raw.trim();
            if name.is_empty() || !seen.insert(name.to_owned()) {
                continue;
            }
            if state.active.contains(name) {
                outcome.already_active.push(name.to_owned());
            } else if state.deferred_catalog.contains_key(name) {
                state.active.insert(name.to_owned());
                state.pending_model_sync.push(name.to_owned());
                outcome.expanded.push(name.to_owned());
            } else {
                outcome.unknown.push(name.to_owned());
            }
        }

        outcome
    }

    pub(crate) fn remaining_deferred(&self) -> Vec<String> {
        let state = self.state.lock().expect("tool expansion lock poisoned");
        state
            .deferred_catalog
            .keys()
            .filter(|name| !state.active.contains(name.as_str()))
            .cloned()
            .collect()
    }
}

pub struct ToolRegistry {
    tools: HashMap<String, RegisteredTool>,
    expansion: Arc<Mutex<ExpansionState>>,
}

/// One tool contributed to a [`ToolSink`]: the tool, how its calls render, and
/// whether its schema is deferred until `tool_expand` is invoked.
pub struct ToolContribution {
    pub tool: Arc<dyn DynTool>,
    pub presenter: Arc<dyn Presenter>,
    pub deferred: bool,
    pub summary: Option<String>,
}

/// A contribution-style tool collection: plugins push tools in, the host
/// drains them into the agent's registry. Cloneable, so every plugin holds a
/// handle to the same sink while it runs.
#[derive(Clone, Default)]
pub struct ToolSink {
    tools: Arc<Mutex<Vec<ToolContribution>>>,
    catalog: ToolCatalog,
}

impl ToolSink {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a persistent shared catalog of every tool pushed into this sink
    /// (retained even after [`Self::take`] drains contributions into the main
    /// agent).
    pub fn catalog(&self) -> ToolCatalog {
        self.catalog.clone()
    }

    pub fn push_boxed(&self, tool: Box<dyn DynTool>) {
        self.push_boxed_with_presenter(tool, Box::new(DefaultPresenter));
    }

    pub fn push(&self, tool: impl DynTool + 'static) {
        self.push_boxed(Box::new(tool));
    }

    pub fn push_shared_with_presenter(
        &self,
        tool: Arc<dyn DynTool>,
        presenter: Arc<dyn Presenter>,
    ) {
        self.catalog
            .insert(Arc::clone(&tool), Arc::clone(&presenter), None);
        self.tools
            .lock()
            .expect("tool sink lock poisoned")
            .push(ToolContribution {
                tool,
                presenter,
                deferred: false,
                summary: None,
            });
    }

    pub fn push_boxed_with_presenter(&self, tool: Box<dyn DynTool>, presenter: Box<dyn Presenter>) {
        self.push_shared_with_presenter(Arc::from(tool), Arc::from(presenter));
    }

    pub fn push_with_presenter(
        &self,
        tool: impl DynTool + 'static,
        presenter: impl Presenter + 'static,
    ) {
        self.push_boxed_with_presenter(Box::new(tool), Box::new(presenter));
    }

    /// Registers a tool whose full JSON schema is hidden by default until the
    /// model invokes `tool_expand`. `summary` appears in the initial
    /// `<deferred_tools>` catalog (falling back to the tool's first sentence).
    pub fn push_deferred_boxed_with_presenter(
        &self,
        tool: Box<dyn DynTool>,
        presenter: Box<dyn Presenter>,
        summary: Option<String>,
    ) {
        let tool: Arc<dyn DynTool> = Arc::from(tool);
        let presenter: Arc<dyn Presenter> = Arc::from(presenter);
        self.catalog.insert(
            Arc::clone(&tool),
            Arc::clone(&presenter),
            summary.as_deref(),
        );
        self.tools
            .lock()
            .expect("tool sink lock poisoned")
            .push(ToolContribution {
                tool,
                presenter,
                deferred: true,
                summary,
            });
    }

    pub fn push_deferred_with_presenter(
        &self,
        tool: impl DynTool + 'static,
        presenter: impl Presenter + 'static,
        summary: impl Into<String>,
    ) {
        self.push_deferred_boxed_with_presenter(
            Box::new(tool),
            Box::new(presenter),
            Some(summary.into()),
        );
    }

    pub fn push_deferred(&self, tool: impl DynTool + 'static, summary: impl Into<String>) {
        self.push_deferred_with_presenter(tool, DefaultPresenter, summary);
    }

    /// Drains every collected tool. Later pushes start a fresh batch.
    pub fn take(&self) -> Vec<ToolContribution> {
        std::mem::take(&mut *self.tools.lock().expect("tool sink lock poisoned"))
    }

    pub fn len(&self) -> usize {
        self.tools.lock().expect("tool sink lock poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
            expansion: Arc::new(Mutex::new(ExpansionState::default())),
        }
    }

    pub fn register<T>(&mut self, tool: T) -> &mut Self
    where
        T: DynTool + 'static,
    {
        self.register_with_presenter(tool, DefaultPresenter)
    }

    pub fn register_boxed(&mut self, tool: Box<dyn DynTool>) -> &mut Self {
        self.insert_shared(Arc::from(tool), Arc::new(DefaultPresenter), false, None)
    }

    pub fn register_boxed_with_presenter(
        &mut self,
        tool: Box<dyn DynTool>,
        presenter: Box<dyn Presenter>,
    ) -> &mut Self {
        self.insert_shared(Arc::from(tool), Arc::from(presenter), false, None)
    }

    pub fn register_with_presenter<T, P>(&mut self, tool: T, presenter: P) -> &mut Self
    where
        T: DynTool + 'static,
        P: Presenter + 'static,
    {
        self.insert_shared(Arc::new(tool), Arc::new(presenter), false, None)
    }

    pub fn register_contribution(&mut self, contribution: ToolContribution) -> &mut Self {
        self.insert_shared(
            contribution.tool,
            contribution.presenter,
            contribution.deferred,
            contribution.summary,
        )
    }

    fn insert_shared(
        &mut self,
        tool: Arc<dyn DynTool>,
        presenter: Arc<dyn Presenter>,
        deferred: bool,
        summary: Option<String>,
    ) -> &mut Self {
        let name = tool.name().to_owned();
        let resolved_summary = summary
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| first_sentence(tool.description()));

        {
            let mut state = self.expansion.lock().expect("tool expansion lock poisoned");
            if deferred {
                state.active.remove(&name);
                state.deferred_catalog.insert(name.clone(), resolved_summary);
            } else {
                state.deferred_catalog.remove(&name);
                state.active.insert(name.clone());
            }
        }

        let replaced = self
            .tools
            .insert(
                name.clone(),
                RegisteredTool {
                    tool,
                    presenter,
                    deferred,
                },
            )
            .is_some();

        tracing::debug!(
            event = "tool.registered",
            tool_name = name,
            deferred,
            replaced,
            tool_count = self.tools.len()
        );
        self
    }

    pub(crate) fn expansion_handle(&self) -> ToolExpansionHandle {
        ToolExpansionHandle {
            state: Arc::clone(&self.expansion),
        }
    }

    pub fn has_deferred_tools(&self) -> bool {
        !self
            .expansion
            .lock()
            .expect("tool expansion lock poisoned")
            .deferred_catalog
            .is_empty()
    }

    pub fn deferred_catalog(&self) -> Vec<(String, String)> {
        self.expansion
            .lock()
            .expect("tool expansion lock poisoned")
            .deferred_catalog
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Pre-activates deferred tools (e.g. when resuming a session that already
    /// expanded them) without queuing duplicate `pending_model_sync` entries,
    /// because [`Self::definitions`] is called right after during startup.
    pub fn preactivate_deferred(&self, names: impl IntoIterator<Item = String>) {
        let mut state = self.expansion.lock().expect("tool expansion lock poisoned");
        for name in names {
            if state.deferred_catalog.contains_key(&name) {
                state.active.insert(name);
            }
        }
    }

    /// Returns definitions for every currently active tool in deterministic
    /// name order (keeping prompt-cache prefixes stable across restarts).
    pub fn definitions(&self) -> anyhow::Result<Vec<ToolDefinition>> {
        let mut active_names: Vec<String> = {
            let mut state = self.expansion.lock().expect("tool expansion lock poisoned");
            state.pending_model_sync.clear();
            state.active.iter().cloned().collect()
        };
        active_names.sort();

        let definitions = active_names
            .iter()
            .filter_map(|name| self.tools.get(name))
            .map(|registered| registered.tool.definition())
            .collect::<anyhow::Result<Vec<_>>>()?;

        tracing::debug!(
            event = "tool.definitions.generated",
            tool_count = definitions.len()
        );
        Ok(definitions)
    }

    /// Drains any deferred tools newly expanded since the previous model
    /// request, preserving activation order so existing tools stay cache-hot.
    pub fn take_newly_expanded_definitions(&self) -> anyhow::Result<Vec<ToolDefinition>> {
        let newly_expanded: Vec<String> = {
            let mut state = self.expansion.lock().expect("tool expansion lock poisoned");
            std::mem::take(&mut state.pending_model_sync)
        };
        if newly_expanded.is_empty() {
            return Ok(Vec::new());
        }

        newly_expanded
            .iter()
            .filter_map(|name| self.tools.get(name))
            .map(|registered| registered.tool.definition())
            .collect()
    }

    /// Resets expanded deferred tools back to hidden (e.g. on `/clear`),
    /// returning `true` if any deferred tools were active.
    pub fn reset_expansions(&self) -> bool {
        let mut state = self.expansion.lock().expect("tool expansion lock poisoned");
        state.pending_model_sync.clear();
        let mut changed = false;
        for (name, registered) in &self.tools {
            if registered.deferred && state.active.remove(name) {
                changed = true;
            }
        }
        changed
    }

    pub fn present_running(&self, call: &ToolCall) -> Presentation {
        self.tools
            .get(call.name())
            .map(|registered| registered.presenter.running(call))
            .unwrap_or_else(|| DefaultPresenter.running(call))
    }

    pub fn present_progress(&self, call: &ToolCall, update: &ToolProgress) -> Presentation {
        self.tools
            .get(call.name())
            .map(|registered| registered.presenter.progress(call, update))
            .unwrap_or_else(|| DefaultPresenter.progress(call, update))
    }

    pub fn present_completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        self.tools
            .get(call.name())
            .map(|registered| registered.presenter.completed(call, result))
            .unwrap_or_else(|| DefaultPresenter.completed(call, result))
    }

    pub fn compact(&self, name: &str, summary: &Summary) -> anyhow::Result<Option<String>> {
        let Some(registered) = self.tools.get(name) else {
            return Ok(None);
        };

        let Some(detail) = registered.tool.compact(summary)? else {
            return Ok(None);
        };

        Ok(Some(format!(
            "<tool-summary>Older tool output truncated. Tool {name:?} succeeded. {detail}</tool-summary>"
        )))
    }

    pub async fn call(&self, call: &ToolCall) -> ToolCallResult {
        self.call_with_progress(call, ToolProgressReporter::noop())
            .await
    }

    pub async fn call_with_progress(
        &self,
        call: &ToolCall,
        progress: ToolProgressReporter,
    ) -> ToolCallResult {
        let started = Instant::now();
        let span = tracing::info_span!("tool.call", tool_name = call.name());
        let _guard = span.enter();

        tracing::info!(event = "tool.call.started");

        let Some(registered) = self.tools.get(call.name()) else {
            tracing::warn!(
                event = "tool.call.completed",
                outcome = "failure",
                error_class = "unknown_tool",
                duration_ms = started.elapsed().as_millis() as u64
            );
            return ToolCallResult::failure(
                call.id().clone(),
                format!("Failed to find tool: {}", call.name()),
            );
        };

        if registered.deferred {
            let is_active = self
                .expansion
                .lock()
                .expect("tool expansion lock poisoned")
                .active
                .contains(call.name());
            if !is_active {
                tracing::warn!(
                    event = "tool.call.completed",
                    outcome = "failure",
                    error_class = "deferred_tool_not_expanded",
                    duration_ms = started.elapsed().as_millis() as u64
                );
                return ToolCallResult::failure(
                    call.id().clone(),
                    format!(
                        "Tool {:?} is deferred and not expanded yet. Call `tool_expand` with `names: [{:?}]` first to load its schema.",
                        call.name(),
                        call.name()
                    ),
                );
            }
        }

        match registered
            .tool
            .call_with_progress(call.arguments().clone(), progress)
            .await
        {
            Ok(output) => {
                tracing::info!(
                    event = "tool.call.completed",
                    outcome = "success",
                    duration_ms = started.elapsed().as_millis() as u64
                );
                ToolCallResult::success_with_summary(
                    call.id().clone(),
                    output.value,
                    output.summary,
                )
                .with_images(output.images)
            }
            Err(error) => {
                tracing::warn!(
                    event = "tool.call.completed",
                    outcome = "failure",
                    error_class = "tool_execution_error",
                    duration_ms = started.elapsed().as_millis() as u64
                );
                ToolCallResult::failure(call.id().clone(), error.to_string())
            }
        }
    }

    pub async fn cancel(&self, call: &ToolCall) -> anyhow::Result<()> {
        let Some(registered) = self.tools.get(call.name()) else {
            return Ok(());
        };

        tracing::info!(event = "tool.cancel.started", tool_name = call.name());
        registered.tool.cancel(call.arguments().clone()).await?;
        tracing::info!(event = "tool.cancel.completed", tool_name = call.name());

        Ok(())
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn first_sentence(description: &str) -> String {
    let trimmed = description.trim();
    if let Some(idx) = trimmed.find(". ") {
        format!("{}.", &trimmed[..idx])
    } else if let Some(first_line) = trimmed.lines().next() {
        first_line.trim().to_owned()
    } else {
        trimmed.to_owned()
    }
}

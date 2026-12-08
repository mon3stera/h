use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};

use super::{
    DefaultPresenter, DynTool, Presentation, Presenter, Summary, ToolCall, ToolCallResult,
    ToolDefinition,
};

struct RegisteredTool {
    tool: Box<dyn DynTool>,
    presenter: Box<dyn Presenter>,
}

pub struct ToolRegistry {
    tools: HashMap<String, RegisteredTool>,
}

/// One tool contributed to a [`ToolSink`]: the tool plus how its calls render.
pub struct ToolContribution {
    pub tool: Box<dyn DynTool>,
    pub presenter: Box<dyn Presenter>,
}

/// A contribution-style tool collection: plugins push tools in, the host
/// drains them into the agent's registry. Cloneable, so every plugin holds a
/// handle to the same sink while it runs.
#[derive(Clone, Default)]
pub struct ToolSink {
    tools: Arc<Mutex<Vec<ToolContribution>>>,
}

impl ToolSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_boxed(&self, tool: Box<dyn DynTool>) {
        self.push_boxed_with_presenter(tool, Box::new(DefaultPresenter));
    }

    pub fn push(&self, tool: impl DynTool + 'static) {
        self.push_boxed(Box::new(tool));
    }

    pub fn push_boxed_with_presenter(&self, tool: Box<dyn DynTool>, presenter: Box<dyn Presenter>) {
        self.tools
            .lock()
            .expect("tool sink lock poisoned")
            .push(ToolContribution { tool, presenter });
    }

    pub fn push_with_presenter(
        &self,
        tool: impl DynTool + 'static,
        presenter: impl Presenter + 'static,
    ) {
        self.push_boxed_with_presenter(Box::new(tool), Box::new(presenter));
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
        }
    }

    pub fn register<T>(&mut self, tool: T) -> &mut Self
    where
        T: DynTool + 'static,
    {
        self.register_with_presenter(tool, DefaultPresenter)
    }

    pub fn register_boxed(&mut self, tool: Box<dyn DynTool>) -> &mut Self {
        self.insert_boxed(tool, Box::new(DefaultPresenter))
    }

    pub fn register_boxed_with_presenter(
        &mut self,
        tool: Box<dyn DynTool>,
        presenter: Box<dyn Presenter>,
    ) -> &mut Self {
        self.insert_boxed(tool, presenter)
    }

    pub fn register_with_presenter<T, P>(&mut self, tool: T, presenter: P) -> &mut Self
    where
        T: DynTool + 'static,
        P: Presenter + 'static,
    {
        self.insert_boxed(Box::new(tool), Box::new(presenter))
    }

    fn insert_boxed(&mut self, tool: Box<dyn DynTool>, presenter: Box<dyn Presenter>) -> &mut Self {
        let name = tool.name().to_owned();
        let replaced = self
            .tools
            .insert(name.clone(), RegisteredTool { tool, presenter })
            .is_some();

        tracing::debug!(
            event = "tool.registered",
            tool_name = name,
            replaced,
            tool_count = self.tools.len()
        );
        self
    }

    pub fn definitions(&self) -> anyhow::Result<Vec<ToolDefinition>> {
        let definitions = self
            .tools
            .values()
            .map(|registered| registered.tool.definition())
            .collect::<anyhow::Result<Vec<_>>>()?;

        tracing::debug!(
            event = "tool.definitions.generated",
            tool_count = definitions.len()
        );
        Ok(definitions)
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

        match registered.tool.call(call.arguments().clone()).await {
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

use std::{collections::VecDeque, num::NonZeroUsize, path::PathBuf, sync::Arc};

use crate::{
    bus::EventBus,
    context::{Context, DEFAULT_TOOL_SUMMARY_TURN_INTERVAL, archive_dir},
    event::{AgentCommand, AgentViewEvent},
    input::UserInput,
    model::Model,
    pipeline::{
        AgentPostStep, AgentPreRequest, AgentSessionBound, AgentToolGate, ContextProjection,
        ContextProjectorService, SessionBoundEvent,
    },
    tool::{DynTool, Presenter, ToolRegistry},
};
use chorda::Ctx;
use tokio::{
    sync::mpsc::{Receiver, UnboundedReceiver, error::TryRecvError},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use tokens::AuthoritativeSnapshot;

mod btw;
mod compact;
mod metrics;
mod session;
mod stream;
mod tokens;
mod turn;

#[cfg(test)]
mod tests;

pub enum NextTurn {
    Prompt(UserInput),
    Continue,
    Stop,
}

pub struct Agent<P> {
    view_bus: Arc<EventBus<AgentViewEvent>>,
    context: Context,
    tool: Arc<ToolRegistry>,
    provider: Arc<P>,
    /// The kernel context the extension-point waterfalls dispatch through.
    /// `None` keeps the loop running its built-in behaviors directly.
    ctx: Option<Ctx>,
    turn: NextTurn,
    context_window: usize,
    auto_compact_token_limit: usize,
    compact_available: bool,
    tool_summary_turn_interval: NonZeroUsize,
    max_requests: Option<usize>,
    archive_dir: PathBuf,
    archive_enabled: bool,
    report_context_breakdown: bool,
    /// The most recent provider-reported context size, when one exists. `None`
    /// means the context has no measured base yet (or it was invalidated by a
    /// compaction) and all counts come from the local estimator.
    authoritative: Option<AuthoritativeSnapshot>,
}

impl<P> Agent<P>
where
    P: Model,
{
    pub fn new(provider: P) -> Self {
        let mut context = Context::new();
        context.set_identity(provider.identity());

        Self {
            view_bus: Arc::new(EventBus::new()),
            context,
            tool: Arc::new(ToolRegistry::new()),
            provider: Arc::new(provider),
            ctx: None,
            turn: NextTurn::Continue,
            context_window: usize::MAX,
            auto_compact_token_limit: usize::MAX,
            compact_available: true,
            tool_summary_turn_interval: NonZeroUsize::new(DEFAULT_TOOL_SUMMARY_TURN_INTERVAL)
                .expect("the default tool summary interval is non-zero"),
            max_requests: None,
            archive_dir: archive_dir(),
            archive_enabled: true,
            report_context_breakdown: false,
            authoritative: None,
        }
    }

    pub fn with_context_window(&mut self, window: usize) -> &mut Self {
        assert!(window > 0, "the context window must be non-zero");
        self.context_window = window;
        self
    }

    pub fn with_max_requests(&mut self, limit: usize) -> &mut Self {
        assert!(limit > 0, "max_requests must be non-zero");
        self.max_requests = Some(limit);
        self
    }

    pub fn with_auto_compact_token_limit(&mut self, limit: usize) -> &mut Self {
        assert!(limit > 0, "the auto compact token limit must be non-zero");
        self.auto_compact_token_limit = limit;
        self
    }

    pub fn with_tool_summary_turn_interval(&mut self, interval: NonZeroUsize) -> &mut Self {
        self.tool_summary_turn_interval = interval;
        self
    }

    /// Attaches the kernel context the loop dispatches its extension-point
    /// waterfalls ([`AgentPreRequest`], [`AgentToolGate`], [`AgentPostStep`])
    /// through. Middlewares registered on the context — typically by plugins
    /// in descendant realms — wrap the loop's built-in behaviors.
    pub fn with_kernel_ctx(&mut self, ctx: Ctx) -> &mut Self {
        self.ctx = Some(ctx);
        self
    }

    fn tool_registry_mut(&mut self) -> &mut ToolRegistry {
        Arc::get_mut(&mut self.tool).expect("tools must be registered before the agent runs")
    }

    pub fn register_tool<T>(&mut self, tool: T) -> &mut Self
    where
        T: DynTool + 'static,
    {
        self.tool_registry_mut().register(tool);
        self
    }

    pub fn register_tool_boxed(&mut self, tool: Box<dyn DynTool>) -> &mut Self {
        self.tool_registry_mut().register_boxed(tool);
        self
    }

    pub fn register_tool_with_presenter<T, R>(&mut self, tool: T, presenter: R) -> &mut Self
    where
        T: DynTool + 'static,
        R: Presenter + 'static,
    {
        self.tool_registry_mut()
            .register_with_presenter(tool, presenter);
        self
    }

    pub fn with_system_prompt(&mut self, prompt: impl Into<String>) -> &mut Self {
        self.context.inject_system_prompt(prompt.into());
        self
    }

    pub fn with_archive_dir(&mut self, directory: impl Into<PathBuf>) -> &mut Self {
        self.archive_dir = directory.into();
        self
    }

    /// Enables or disables automatic session archiving after each turn in
    /// [`Agent::run`]. Headless sessions disable archiving so ephemeral runs
    /// do not pollute the session history.
    pub fn with_archiving(&mut self, enabled: bool) -> &mut Self {
        self.archive_enabled = enabled;
        self
    }

    /// Report local token breakdowns to frontends that display them.
    pub fn with_context_breakdown(&mut self, enabled: bool) -> &mut Self {
        self.report_context_breakdown = enabled;
        self
    }

    pub fn subscribe_view(&self) -> UnboundedReceiver<AgentViewEvent> {
        self.view_bus.subscribe()
    }

    /// Replaces the agent's view-event bus with one owned by the host or
    /// kernel (for example [`AgentLoopPlugin`](crate::loop_plugin::AgentLoopPlugin),
    /// which publishes the same bus as the [`ViewEvents`](crate::loop_plugin::ViewEvents)
    /// service).
    pub fn with_view_bus(&mut self, bus: Arc<EventBus<AgentViewEvent>>) -> &mut Self {
        self.view_bus = bus;
        self
    }

    /// Adopts every tool contributed to `sink` into the registry. This is how
    /// plugin-contributed tools enter the agent; call it once, after the
    /// tool plugins are ready and before [`Agent::initialize`].
    pub fn adopt_tools(&mut self, sink: &crate::tool::ToolSink) -> usize {
        let contributions = sink.take();
        let count = contributions.len();

        for contribution in contributions {
            self.tool_registry_mut().register_contribution(contribution);
        }

        count
    }

    pub(super) fn projection_generation(&self) -> u64 {
        self.ctx
            .as_ref()
            .and_then(|ctx| ctx.get::<ContextProjectorService>())
            .map_or(0, |service| service.0.generation())
    }

    pub(super) fn projected_messages(&self, include_buf: bool) -> Vec<crate::context::Message> {
        self.project_context(include_buf).messages
    }

    fn project_context(&self, include_buf: bool) -> ContextProjection {
        if let Some(service) = self
            .ctx
            .as_ref()
            .and_then(|ctx| ctx.get::<ContextProjectorService>())
        {
            let streaming_buf = include_buf
                .then(|| self.context.buf())
                .filter(|buf| !buf.trim().is_empty());
            return service.0.project_with_sources(
                &self.context.id(),
                self.context.histories(),
                streaming_buf,
            );
        }

        if include_buf {
            self.context.provider_messages_with_buf().into()
        } else {
            self.context.provider_messages().into()
        }
    }

    pub fn initialize(&mut self) -> anyhow::Result<()> {
        if self.tool.has_deferred_tools() {
            let handle = self.tool.expansion_handle();
            self.tool_registry_mut().register_with_presenter(
                crate::tool::ToolExpandTool::new(handle),
                crate::tool::ToolExpandPresenter,
            );
            self.restore_expanded_tools_from_history();
            self.ensure_deferred_tools_prompt();
        }

        let definitions = self.tool.definitions()?;

        Arc::get_mut(&mut self.provider)
            .expect("the provider must be configured before the agent runs")
            .define_tools(definitions)?;
        if let Some(ctx) = &self.ctx {
            ctx.emit(&AgentSessionBound(SessionBoundEvent {
                session_id: self.context.id(),
                resumed: false,
            }));
        }
        self.view_bus.broadcast(AgentViewEvent::Startup {
            model: self.provider.name().to_owned(),
            thinking_effort: self.provider.thinking_effort().map(str::to_owned),
        });
        self.refresh_token_count(None);
        self.broadcast_context_breakdown();

        Ok(())
    }

    /// Appends any deferred tools newly activated via `tool_expand` to the
    /// model's active tool list before the next request, leaving existing tools
    /// and the initial system prompt untouched.
    pub(super) fn sync_expanded_tools(&mut self) -> anyhow::Result<()> {
        let newly_expanded = self.tool.take_newly_expanded_definitions()?;
        if newly_expanded.is_empty() {
            return Ok(());
        }

        if let Some(provider) = Arc::get_mut(&mut self.provider) {
            provider.define_tools(newly_expanded)?;
            self.clear_authoritative();
        } else {
            anyhow::bail!("cannot attach newly expanded tools while another stream holds the model");
        }

        Ok(())
    }

    fn ensure_deferred_tools_prompt(&mut self) {
        let catalog = self.tool.deferred_catalog();
        if catalog.is_empty() {
            return;
        }

        let histories = self.context.histories_mut();
        let system_end = histories
            .iter()
            .take_while(|msg| matches!(msg, crate::context::Message::System(_)))
            .count();
        let already_present = histories[..system_end].iter().any(|msg| {
            matches!(
                msg,
                crate::context::Message::System(text) if text.contains("<deferred_tools>")
            )
        });
        if !already_present {
            histories.insert(
                system_end,
                crate::context::Message::System(crate::tool::format_deferred_tools_prompt(&catalog)),
            );
        }
    }

    fn restore_expanded_tools_from_history(&self) {
        let mut names = Vec::new();
        for msg in self.context.histories() {
            if let crate::context::Message::ToolCall {
                name, arguments, ..
            } = msg
            {
                if name == crate::tool::TOOL_EXPAND_NAME {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments)
                        && let Some(items) = value.get("names").and_then(serde_json::Value::as_array)
                    {
                        for item in items.iter().filter_map(serde_json::Value::as_str) {
                            names.push(item.to_owned());
                        }
                    }
                } else {
                    names.push(name.clone());
                }
            }
        }
        self.tool.preactivate_deferred(names);
    }

    /// Runs the long-lived command loop for an interactive frontend.
    ///
    /// Prompts and session commands retain their order. Cancellation targets
    /// the active turn immediately, while every other command waits for the
    /// current turn boundary.
    pub async fn run(&mut self, mut commands: Receiver<AgentCommand>) {
        let (mut queued, mut accepting) = (VecDeque::new(), true);
        let mut side_jobs = JoinSet::new();

        loop {
            let command = loop {
                if !accepting {
                    break None;
                }

                if let Some(command) = queued.pop_front() {
                    break Some(command);
                }

                match commands.recv().await {
                    Some(AgentCommand::Cancel) => {}
                    Some(command) => break Some(command),
                    None => {
                        accepting = false;
                        break None;
                    }
                }
            };
            let Some(command) = command else {
                break;
            };

            match command {
                AgentCommand::Prompt(prompt) => {
                    self.run_prompt_turn(prompt, &mut commands, &mut queued, &mut accepting)
                        .await;
                }
                AgentCommand::Btw { question, updates } => {
                    while side_jobs.try_join_next().is_some() {}
                    side_jobs.spawn(self.btw_job(question, updates));
                }
                AgentCommand::SystemWakeup { session_id, text } => {
                    // A wakeup queued just before a switch belongs to the old
                    // session and must not enter the new branch's history.
                    if session_id != self.context.id() {
                        continue;
                    }
                    self.run_prompt_turn(
                        UserInput::from(text),
                        &mut commands,
                        &mut queued,
                        &mut accepting,
                    )
                    .await;
                }
                AgentCommand::Run(command) => {
                    let _ = self.run_command(command).await;
                }
                AgentCommand::Cancel => {}
                AgentCommand::Rebroadcast => self.rebroadcast_all_view(),
            }

            // If the turn and a queued cancellation become ready together, the
            // turn has already ended. Do not carry it into the next prompt.
            loop {
                match commands.try_recv() {
                    Ok(AgentCommand::Cancel) => {}
                    Ok(command) => queued.push_back(command),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        accepting = false;
                        queued.clear();
                        break;
                    }
                }
            }
        }

        tracing::info!(event = "agent.worker.closed");
    }

    async fn run_prompt_turn(
        &mut self,
        prompt: crate::input::UserInput,
        commands: &mut Receiver<AgentCommand>,
        queued: &mut VecDeque<AgentCommand>,
        accepting: &mut bool,
    ) {
        let cancellation = CancellationToken::new();
        let result = {
            let turn = self.continue_turn_with_persistence(
                prompt,
                cancellation.clone(),
                self.archive_enabled,
            );
            tokio::pin!(turn);

            loop {
                tokio::select! {
                    result = &mut turn => break result,
                    command = commands.recv(), if *accepting => match command {
                        Some(AgentCommand::Cancel) => cancellation.cancel(),
                        Some(command) => queued.push_back(command),
                        None => {
                            *accepting = false;
                            queued.clear();
                            cancellation.cancel();
                        }
                    }
                }
            }
        };

        if let Err(error) = result {
            tracing::error!(
                event = "agent.worker.failed",
                operation = "continue_turn",
                error_class = "agent_turn_error",
                error = error.to_string(),
            );
        }
    }
}

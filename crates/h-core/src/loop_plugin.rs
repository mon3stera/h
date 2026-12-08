//! The agent loop as a chorda plugin.
//!
//! [`AgentLoopPlugin`] owns the [`Agent`]: its apply builds the agent from the
//! contributed tool sink, runs the host-supplied bootstrap, then — once the
//! host fires the start signal — initializes, drives the command loop, and
//! archives the session. The completion result reaches the host through the
//! [`LoopDone`] slot.
//!
//! The plugin publishes its services (view events, session info, the done
//! slot) in its own realm. The host reads them through the registering
//! fiber's context — `fiber.ctx()` — because services flow downward through
//! the realm tree, never upward.

use std::{
    num::NonZeroUsize,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use futures::future::BoxFuture;
use tokio::sync::{mpsc, oneshot};

use crate::{
    agent::Agent,
    bus::EventBus,
    event::{AgentCommand, AgentViewEvent},
    model::Model,
    pipeline::{AgentSessionClosed, SessionClosedEvent},
    tool::ToolSink,
};
use chorda::{Ctx, Dependency, Plugin, ServiceKey};

/// The command channel the host drives the loop with. The host owns the
/// sender; the plugin takes the receiver out when the loop starts.
pub struct LoopCommands(pub Arc<tokio::sync::Mutex<Option<mpsc::Receiver<AgentCommand>>>>);

/// Weak sender handle to the main agent's command channel, published as an
/// optional chorda service so background plugins (e.g. subagents) can wake an
/// idle main agent with [`AgentCommand::SystemWakeup`] without keeping the
/// command channel open past frontend shutdown.
#[derive(Clone)]
pub struct LoopCommandSender(pub mpsc::WeakSender<AgentCommand>);

impl LoopCommandSender {
    pub fn from_sender(sender: &mpsc::Sender<AgentCommand>) -> Self {
        Self(sender.downgrade())
    }

    pub fn try_send(
        &self,
        command: AgentCommand,
    ) -> Result<(), mpsc::error::TrySendError<AgentCommand>> {
        match self.0.upgrade() {
            Some(tx) => tx.try_send(command),
            None => Err(mpsc::error::TrySendError::Closed(command)),
        }
    }
}

/// The start signal. The loop initializes and runs only after the host fires
/// it, so the host can subscribe to the view events first and miss nothing.
/// If the host drops the sender instead, the session is abandoned and the
/// done slot reports an error.
pub struct LoopStart(pub Arc<tokio::sync::Mutex<Option<oneshot::Receiver<()>>>>);

/// The loop's view-event bus, for frontends to subscribe to.
#[derive(Clone)]
pub struct ViewEvents(pub Arc<EventBus<AgentViewEvent>>);

impl ViewEvents {
    pub fn new() -> Self {
        Self(Arc::new(EventBus::new()))
    }

    pub fn broadcast(&self, event: AgentViewEvent) {
        self.0.broadcast(event);
    }

    pub fn subscribe(&self) -> tokio::sync::mpsc::UnboundedReceiver<AgentViewEvent> {
        self.0.subscribe()
    }
}

impl Default for ViewEvents {
    fn default() -> Self {
        Self::new()
    }
}

/// What the session is called, what prompts it remembers, and how large its
/// context window is — what a frontend needs to render the session.
pub struct SessionInfo {
    pub session_id: String,
    pub prompts: Vec<String>,
    pub context_window: usize,
}

/// The loop's completion slot: the receiver resolves with the archive result
/// after the command channel closed and the session was archived.
pub struct LoopDone(pub Arc<tokio::sync::Mutex<Option<oneshot::Receiver<anyhow::Result<()>>>>>);

/// Loop construction parameters the host reads from its configuration.
#[derive(Clone)]
pub struct LoopParams {
    pub context_window: usize,
    pub auto_compact_token_limit: usize,
    pub tool_summary_turn_interval: NonZeroUsize,
    /// Replay the whole conversation onto the view bus right after startup,
    /// so a frontend attaching to a resumed session sees the full transcript.
    pub rebroadcast_on_start: bool,
    /// Whether to persist session archives (after each turn and on exit).
    /// Headless runs set this to `false` so ephemeral prompts leave no archive.
    pub archive: bool,
    /// Where sessions archive. `None` keeps the agent's default location.
    pub archive_dir: Option<PathBuf>,
}

/// The host-supplied session bootstrap: resume, prompts, workspace info. The
/// future may borrow the agent for its duration.
pub type LoopBootstrap<P> =
    Box<dyn for<'a> FnOnce(&'a mut Agent<P>) -> BoxFuture<'a, anyhow::Result<()>> + Send>;

/// Runs the main agent loop on its own fiber.
pub struct AgentLoopPlugin<P: Model> {
    provider: Mutex<Option<P>>,
    params: LoopParams,
    bootstrap: Mutex<Option<LoopBootstrap<P>>>,
}

impl<P: Model> AgentLoopPlugin<P> {
    pub fn new(provider: P, params: LoopParams, bootstrap: LoopBootstrap<P>) -> Self {
        Self {
            provider: Mutex::new(Some(provider)),
            params,
            bootstrap: Mutex::new(Some(bootstrap)),
        }
    }
}

#[chorda::async_trait]
impl<P: Model> Plugin for AgentLoopPlugin<P> {
    fn name(&self) -> &str {
        "agent-loop"
    }

    fn inject(&self) -> Vec<Dependency> {
        vec![
            ServiceKey::of::<ToolSink>().into(),
            ServiceKey::of::<LoopCommands>().into(),
            ServiceKey::of::<LoopStart>().into(),
        ]
    }

    fn provides(&self) -> Vec<ServiceKey> {
        vec![
            ServiceKey::of::<ViewEvents>(),
            ServiceKey::of::<SessionInfo>(),
            ServiceKey::of::<LoopDone>(),
        ]
    }

    async fn apply(&self, ctx: Ctx) -> anyhow::Result<()> {
        let (Some(sink), Some(commands), Some(start)) = (
            ctx.get::<ToolSink>(),
            ctx.get::<LoopCommands>(),
            ctx.get::<LoopStart>(),
        ) else {
            anyhow::bail!("the agent loop needs the tool sink, command channel, and start signal");
        };

        let (Some(provider), Some(bootstrap)) = (
            self.provider.lock().expect("provider lock poisoned").take(),
            self.bootstrap
                .lock()
                .expect("bootstrap lock poisoned")
                .take(),
        ) else {
            anyhow::bail!("the agent loop plugin cannot start twice");
        };

        let view_bus = Arc::new(EventBus::new());
        let mut agent = Agent::new(provider);
        agent
            .with_view_bus(Arc::clone(&view_bus))
            .with_kernel_ctx(ctx.clone())
            .with_context_window(self.params.context_window)
            .with_auto_compact_token_limit(self.params.auto_compact_token_limit)
            .with_tool_summary_turn_interval(self.params.tool_summary_turn_interval)
            .with_archiving(self.params.archive);

        if let Some(directory) = &self.params.archive_dir {
            agent.with_archive_dir(directory);
        }

        agent.adopt_tools(&sink);
        bootstrap(&mut agent).await?;

        let (done_tx, done_rx) = oneshot::channel();

        ctx.provide(Arc::new(ViewEvents(view_bus))).await;
        ctx.provide(Arc::new(SessionInfo {
            session_id: agent.session_id(),
            prompts: agent.prompts(),
            context_window: self.params.context_window,
        }))
        .await;

        ctx.provide(Arc::new(LoopDone(Arc::new(tokio::sync::Mutex::new(Some(
            done_rx,
        ))))))
        .await;

        let params = self.params.clone();
        let commands = commands.0.clone();
        let start = start.0.clone();
        let loop_ctx = ctx.clone();

        ctx.spawn(async move {
            let Some(start) = start.lock().await.take() else {
                return;
            };

            if start.await.is_err() {
                let _ = done_tx.send(Err(anyhow::anyhow!("the session start signal was dropped")));
                return;
            }

            let Some(command_rx) = commands.lock().await.take() else {
                let _ = done_tx.send(Err(anyhow::anyhow!(
                    "the agent loop command channel is missing"
                )));
                return;
            };

            if let Err(error) = agent.initialize() {
                let _ = done_tx.send(Err(error));
                return;
            }

            if params.rebroadcast_on_start {
                agent.rebroadcast_all_view();
            }

            agent.run(command_rx).await;

            loop_ctx.emit(&AgentSessionClosed(SessionClosedEvent {
                session_id: agent.session_id(),
            }));

            let archived = if params.archive {
                let result = agent.archive().await;

                if let Err(error) = &result {
                    tracing::error!(
                        event = "agent.archive.failed",
                        operation = "archive",
                        error_class = "archive_error",
                        error = error.to_string(),
                    );
                }

                result
            } else {
                Ok(())
            };

            let _ = done_tx.send(archived);
        });

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use futures::stream;

    use super::*;
    use crate::{
        context::Message,
        event::{CompletedReason, ModelSignal},
        input::UserInput,
        tool::ToolDefinition,
    };
    use chorda::Kernel;

    /// Streams one short final response.
    struct TextProvider {
        requests: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Model for TextProvider {
        fn name(&self) -> &str {
            "test-model"
        }

        fn thinking_effort(&self) -> Option<&str> {
            None
        }

        fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
            Ok(())
        }

        async fn stream(
            &self,
            _input: &[Message],
        ) -> anyhow::Result<crate::model::ModelEventStream> {
            let request = self
                .requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            let signals = match request {
                0 => vec![
                    ModelSignal::TextDelta("hello".to_owned()),
                    ModelSignal::Completed {
                        reason: CompletedReason::Final,
                        usage: None,
                    },
                ],
                _ => Vec::new(),
            };

            Ok(Box::pin(stream::iter(signals.into_iter().map(Ok))))
        }
    }

    #[tokio::test]
    async fn the_loop_completes_and_publishes_its_services() {
        let kernel = Kernel::new();
        let root = kernel.root_ctx();

        let sink = ToolSink::new();
        let (command_tx, command_rx) = mpsc::channel::<AgentCommand>(8);
        let (start_tx, start_rx) = oneshot::channel();

        root.provide(Arc::new(sink.clone())).await;
        root.provide(Arc::new(LoopCommands(Arc::new(tokio::sync::Mutex::new(
            Some(command_rx),
        )))))
        .await;
        root.provide(Arc::new(LoopStart(Arc::new(tokio::sync::Mutex::new(
            Some(start_rx),
        )))))
        .await;

        let archive_dir =
            std::env::temp_dir().join(format!("h-loop-plugin-test-{}", uuid::Uuid::new_v4()));
        let plugin = AgentLoopPlugin::new(
            TextProvider {
                requests: AtomicUsize::new(0),
            },
            LoopParams {
                context_window: 100_000,
                auto_compact_token_limit: usize::MAX,
                tool_summary_turn_interval: NonZeroUsize::new(1).unwrap(),
                rebroadcast_on_start: false,
                archive: true,
                archive_dir: Some(archive_dir.clone()),
            },
            Box::new(|_agent| Box::pin(async { Ok(()) })),
        );

        let loop_fiber = root.register(plugin);
        loop_fiber.wait_ready().await.expect("the loop starts");

        // The host reads the plugin's services through the fiber's lens.
        let lens = loop_fiber.ctx();
        let view = lens.get::<ViewEvents>().expect("view events published");
        let done = lens.get::<LoopDone>().expect("done slot published");
        let info = lens.get::<SessionInfo>().expect("session info published");

        assert!(!info.session_id.is_empty());

        let mut events = view.0.subscribe();

        start_tx.send(()).expect("the loop still waits for start");
        command_tx
            .send(AgentCommand::Prompt(UserInput::from("hi")))
            .await
            .expect("the loop still reads commands");

        // The turn ends when the view bus reports completion; only then is
        // closing the command channel safe — a closed channel cancels an
        // in-flight turn, which would race the response itself.
        let mut saw_text = false;

        while let Some(event) = events.recv().await {
            saw_text |= matches!(event, AgentViewEvent::TextDelta(_));

            if matches!(event, AgentViewEvent::Completed) {
                break;
            }
        }

        drop(command_tx);

        let done_rx = done.0.lock().await.take().expect("done receiver");
        done_rx
            .await
            .expect("the loop reports its completion")
            .expect("the session archives cleanly");

        assert!(saw_text, "the response reached the view bus");

        kernel.dispose().await;
        let _ = std::fs::remove_dir_all(&archive_dir);
    }

    #[tokio::test]
    async fn a_dropped_start_signal_abandons_the_session_with_an_error() {
        let kernel = Kernel::new();
        let root = kernel.root_ctx();

        let sink = ToolSink::new();
        let (_command_tx, command_rx) = mpsc::channel::<AgentCommand>(8);
        let (start_tx, start_rx) = oneshot::channel();

        root.provide(Arc::new(sink.clone())).await;
        root.provide(Arc::new(LoopCommands(Arc::new(tokio::sync::Mutex::new(
            Some(command_rx),
        )))))
        .await;
        root.provide(Arc::new(LoopStart(Arc::new(tokio::sync::Mutex::new(
            Some(start_rx),
        )))))
        .await;

        let archive_dir =
            std::env::temp_dir().join(format!("h-loop-plugin-test-{}", uuid::Uuid::new_v4()));
        let plugin = AgentLoopPlugin::new(
            TextProvider {
                requests: AtomicUsize::new(0),
            },
            LoopParams {
                context_window: 100_000,
                auto_compact_token_limit: usize::MAX,
                tool_summary_turn_interval: NonZeroUsize::new(1).unwrap(),
                rebroadcast_on_start: false,
                archive: true,
                archive_dir: Some(archive_dir.clone()),
            },
            Box::new(|_agent| Box::pin(async { Ok(()) })),
        );

        let loop_fiber = root.register(plugin);
        loop_fiber.wait_ready().await.expect("the loop starts");

        let done = loop_fiber
            .ctx()
            .get::<LoopDone>()
            .expect("done slot published");

        drop(start_tx);

        let done_rx = done.0.lock().await.take().expect("done receiver");
        let error = done_rx
            .await
            .expect("the loop reports its completion")
            .expect_err("a dropped start signal must not archive a session");

        assert!(error.to_string().contains("start signal"));

        kernel.dispose().await;
        let _ = std::fs::remove_dir_all(&archive_dir);
    }

    #[tokio::test]
    async fn sibling_plugin_middlewares_fire_through_the_loop_plugin() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use serde_json::{Value, json};

        use crate::{
            pipeline::{AgentPostStep, AgentPreRequest, AgentToolGate},
            tool::{DynTool, Summary, ToolCall, ToolCallResult, ToolOutput},
        };

        struct PanicIfCalledTool {
            called: Arc<AtomicBool>,
        }

        #[async_trait::async_trait]
        impl DynTool for PanicIfCalledTool {
            fn name(&self) -> &str {
                "blocked"
            }

            fn description(&self) -> &str {
                "must be blocked by policy middleware"
            }

            fn input_schema(&self) -> Value {
                json!({ "type": "object" })
            }

            fn definition(&self) -> anyhow::Result<ToolDefinition> {
                Ok(ToolDefinition {
                    name: "blocked".to_owned(),
                    description: "must be blocked by policy middleware".to_owned(),
                    arguments: json!({ "type": "object" }),
                })
            }

            async fn call(&self, _arguments: Value) -> anyhow::Result<ToolOutput<Value>> {
                self.called.store(true, Ordering::SeqCst);
                Ok(ToolOutput::new(json!({ "ok": true })))
            }

            fn compact(&self, _summary: &Summary) -> anyhow::Result<Option<String>> {
                Ok(None)
            }

            async fn cancel(&self, _arguments: Value) -> anyhow::Result<()> {
                Ok(())
            }
        }

        struct ToolCallThenDoneProvider {
            requests: AtomicUsize,
            seen_messages: Arc<Mutex<Vec<Vec<Message>>>>,
        }

        #[async_trait::async_trait]
        impl Model for ToolCallThenDoneProvider {
            fn name(&self) -> &str {
                "test-model"
            }

            fn thinking_effort(&self) -> Option<&str> {
                None
            }

            fn define_tools(&mut self, _specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
                Ok(())
            }

            async fn stream(
                &self,
                input: &[Message],
            ) -> anyhow::Result<crate::model::ModelEventStream> {
                self.seen_messages
                    .lock()
                    .expect("seen_messages lock")
                    .push(input.to_vec());

                let request = self.requests.fetch_add(1, Ordering::SeqCst);
                let signals = match request {
                    0 => vec![
                        ModelSignal::ToolCallStarted(ToolCall::new("call-1", "blocked", json!({}))),
                        ModelSignal::Completed {
                            reason: CompletedReason::NeedCall,
                            usage: None,
                        },
                    ],
                    1 => vec![
                        ModelSignal::TextDelta("acknowledged".to_owned()),
                        ModelSignal::Completed {
                            reason: CompletedReason::Final,
                            usage: None,
                        },
                    ],
                    _ => Vec::new(),
                };

                Ok(Box::pin(stream::iter(signals.into_iter().map(Ok))))
            }
        }

        struct PolicyPlugin {
            gate_hits: Arc<AtomicUsize>,
            pre_request_hits: Arc<AtomicUsize>,
            post_step_hits: Arc<AtomicUsize>,
        }

        #[chorda::async_trait]
        impl Plugin for PolicyPlugin {
            fn name(&self) -> &str {
                "test-policy"
            }

            async fn apply(&self, ctx: Ctx) -> anyhow::Result<()> {
                let gate_hits = Arc::clone(&self.gate_hits);
                ctx.middleware::<AgentToolGate, _, _>(move |call, _next| {
                    let gate_hits = Arc::clone(&gate_hits);
                    async move {
                        gate_hits.fetch_add(1, Ordering::SeqCst);
                        ToolCallResult::failure(call.id().clone(), "denied by sibling plugin")
                    }
                });

                let pre_request_hits = Arc::clone(&self.pre_request_hits);
                ctx.middleware::<AgentPreRequest, _, _>(move |mut messages, next| {
                    let pre_request_hits = Arc::clone(&pre_request_hits);
                    async move {
                        pre_request_hits.fetch_add(1, Ordering::SeqCst);
                        messages.push(Message::System("middleware-tag".to_owned()));
                        next.run(messages).await
                    }
                });

                let post_step_hits = Arc::clone(&self.post_step_hits);
                ctx.middleware::<AgentPostStep, _, _>(move |report, next| {
                    let post_step_hits = Arc::clone(&post_step_hits);
                    async move {
                        post_step_hits.fetch_add(1, Ordering::SeqCst);
                        next.run(report).await
                    }
                });

                Ok(())
            }
        }

        let kernel = Kernel::new();
        let root = kernel.root_ctx();

        let sink = ToolSink::new();
        let tool_called = Arc::new(AtomicBool::new(false));
        sink.push(PanicIfCalledTool {
            called: Arc::clone(&tool_called),
        });

        let (command_tx, command_rx) = mpsc::channel::<AgentCommand>(8);
        let (start_tx, start_rx) = oneshot::channel();

        root.provide(Arc::new(sink)).await;
        root.provide(Arc::new(LoopCommands(Arc::new(tokio::sync::Mutex::new(
            Some(command_rx),
        )))))
        .await;
        root.provide(Arc::new(LoopStart(Arc::new(tokio::sync::Mutex::new(
            Some(start_rx),
        )))))
        .await;

        let gate_hits = Arc::new(AtomicUsize::new(0));
        let pre_request_hits = Arc::new(AtomicUsize::new(0));
        let post_step_hits = Arc::new(AtomicUsize::new(0));

        let policy_fiber = root.register(PolicyPlugin {
            gate_hits: Arc::clone(&gate_hits),
            pre_request_hits: Arc::clone(&pre_request_hits),
            post_step_hits: Arc::clone(&post_step_hits),
        });
        policy_fiber.wait_ready().await.expect("policy starts");

        let archive_dir =
            std::env::temp_dir().join(format!("h-loop-plugin-test-{}", uuid::Uuid::new_v4()));
        let seen_messages = Arc::new(Mutex::new(Vec::new()));
        let plugin = AgentLoopPlugin::new(
            ToolCallThenDoneProvider {
                requests: AtomicUsize::new(0),
                seen_messages: Arc::clone(&seen_messages),
            },
            LoopParams {
                context_window: 100_000,
                auto_compact_token_limit: usize::MAX,
                tool_summary_turn_interval: NonZeroUsize::new(1).unwrap(),
                rebroadcast_on_start: false,
                archive: true,
                archive_dir: Some(archive_dir.clone()),
            },
            Box::new(|_agent| Box::pin(async { Ok(()) })),
        );

        let loop_fiber = root.register(plugin);
        loop_fiber.wait_ready().await.expect("the loop starts");

        let lens = loop_fiber.ctx();
        let view = lens.get::<ViewEvents>().expect("view events published");
        let done = lens.get::<LoopDone>().expect("done slot published");

        let mut events = view.0.subscribe();
        start_tx.send(()).expect("start signal");
        command_tx
            .send(AgentCommand::Prompt(UserInput::from("run blocked tool")))
            .await
            .expect("send prompt");

        while let Some(event) = events.recv().await {
            if matches!(event, AgentViewEvent::TurnFinished { .. }) {
                break;
            }
        }

        drop(command_tx);
        let done_rx = done.0.lock().await.take().expect("done receiver");
        done_rx.await.expect("loop done").expect("archive succeeds");

        assert_eq!(gate_hits.load(Ordering::SeqCst), 1);
        assert!(
            !tool_called.load(Ordering::SeqCst),
            "denied tool call must never reach the underlying tool"
        );
        assert_eq!(pre_request_hits.load(Ordering::SeqCst), 2);
        assert_eq!(post_step_hits.load(Ordering::SeqCst), 2);

        {
            let seen = seen_messages.lock().expect("seen_messages lock");
            assert_eq!(seen.len(), 2);
            assert!(
                seen[0]
                    .iter()
                    .any(|m| matches!(m, Message::System(s) if s == "middleware-tag")),
                "AgentPreRequest middleware should have injected a system message"
            );
            assert!(
                seen[1].iter().any(|m| matches!(
                    m,
                    Message::ToolCallResult { output, .. } if output.contains("denied by sibling plugin")
                )),
                "denied tool result should be fed back to the provider"
            );
        }

        kernel.dispose().await;
        let _ = std::fs::remove_dir_all(&archive_dir);
    }
}

//! Headless single-prompt frontend as a chorda plugin.
//!
//! [`HeadlessPlugin`] mirrors `TuiPlugin` for non-interactive runs (`h -p`):
//! it subscribes to the loop's [`ViewEvents`] during setup, submits a single
//! prompt on the command channel, collects only the final response text, drops
//! the command channel so the loop unwinds cleanly, and reports the outcome
//! through [`HeadlessResult`].

use std::sync::{Arc, Mutex};

use chorda::{Ctx, Dependency, Plugin, ServiceKey};
use tokio::sync::{mpsc, oneshot};

use crate::{
    event::{AgentCommand, AgentViewEvent},
    input::UserInput,
    loop_plugin::ViewEvents,
};

/// The headless turn's outcome. The host takes the receiver out of the slot
/// and awaits it — `Ok(text)` for the final assistant reply, or `Err` when the
/// turn failed.
pub struct HeadlessResult(
    pub Arc<tokio::sync::Mutex<Option<oneshot::Receiver<anyhow::Result<String>>>>>,
);

/// Drives one ephemeral prompt through the agent loop plugin and captures its
/// final text response.
pub struct HeadlessPlugin {
    commands: Mutex<Option<mpsc::Sender<AgentCommand>>>,
    prompt: Mutex<Option<UserInput>>,
}

impl HeadlessPlugin {
    pub fn new(commands: mpsc::Sender<AgentCommand>, prompt: impl Into<UserInput>) -> Self {
        Self {
            commands: Mutex::new(Some(commands)),
            prompt: Mutex::new(Some(prompt.into())),
        }
    }
}

#[chorda::async_trait]
impl Plugin for HeadlessPlugin {
    fn name(&self) -> &str {
        "h-headless"
    }

    fn inject(&self) -> Vec<Dependency> {
        vec![ServiceKey::of::<ViewEvents>().into()]
    }

    fn provides(&self) -> Vec<ServiceKey> {
        vec![ServiceKey::of::<HeadlessResult>()]
    }

    async fn apply(&self, ctx: Ctx) -> anyhow::Result<()> {
        let Some(view) = ctx.get::<ViewEvents>() else {
            anyhow::bail!("headless mode needs the view events service");
        };

        let (Some(commands), Some(prompt)) = (
            self.commands.lock().expect("commands lock poisoned").take(),
            self.prompt.lock().expect("prompt lock poisoned").take(),
        ) else {
            anyhow::bail!("the headless plugin cannot start twice");
        };

        // Subscribe before the host fires the loop start signal so no view
        // event from the turn can be missed.
        let mut events = view.0.subscribe();
        let (result_tx, result_rx) = oneshot::channel();

        ctx.provide(Arc::new(HeadlessResult(Arc::new(tokio::sync::Mutex::new(
            Some(result_rx),
        )))))
        .await;

        ctx.spawn(async move {
            let outcome = run_turn(commands, &mut events, prompt).await;
            let _ = result_tx.send(outcome);
        });

        Ok(())
    }
}

async fn run_turn(
    commands: mpsc::Sender<AgentCommand>,
    events: &mut mpsc::UnboundedReceiver<AgentViewEvent>,
    prompt: UserInput,
) -> anyhow::Result<String> {
    if commands.send(AgentCommand::Prompt(prompt)).await.is_err() {
        anyhow::bail!("agent loop closed before accepting the prompt");
    }

    let (mut current, mut final_text) = (String::new(), String::new());

    loop {
        tokio::select! {
            event = events.recv() => match event {
                Some(event) => {
                    if let Some(outcome) = apply_event(event, &mut current, &mut final_text) {
                        drop(commands);
                        return outcome;
                    }
                }
                None => {
                    anyhow::bail!("view event stream closed before the turn finished");
                }
            },
            // If the loop exited early (e.g., `Agent::initialize` failed), the
            // command receiver drops even while `ViewEvents` stays registered
            // in the kernel. Drain any buffered events, then fail fast.
            _ = commands.closed() => {
                while let Ok(event) = events.try_recv() {
                    if let Some(outcome) = apply_event(event, &mut current, &mut final_text) {
                        return outcome;
                    }
                }
                anyhow::bail!("agent loop exited before the turn finished");
            }
        }
    }
}

fn apply_event(
    event: AgentViewEvent,
    current: &mut String,
    final_text: &mut String,
) -> Option<anyhow::Result<String>> {
    match event {
        AgentViewEvent::TextDelta(delta) => {
            current.push_str(&delta);
            None
        }
        AgentViewEvent::Completed => {
            *final_text = std::mem::take(current);
            None
        }
        AgentViewEvent::TurnFinished { error, .. } => match error {
            Some(error) => Some(Err(anyhow::anyhow!(error))),
            None => Some(Ok(std::mem::take(final_text))),
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        num::NonZeroUsize,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use chorda::Kernel;
    use futures::stream;

    use super::*;
    use crate::{
        context::Message,
        event::{CompletedReason, ProviderSignal},
        loop_plugin::{AgentLoopPlugin, LoopCommands, LoopDone, LoopParams, LoopStart},
        provider::Provider,
        tool::{ToolDefinition, ToolSink},
    };

    struct TwoRoundProvider {
        requests: AtomicUsize,
    }

    struct FailingProvider;

    struct TempArchive {
        path: PathBuf,
    }

    impl TempArchive {
        fn new() -> Self {
            Self {
                path: std::env::temp_dir()
                    .join(format!("h-headless-archive-{}", uuid::Uuid::new_v4())),
            }
        }
    }

    impl Drop for TempArchive {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[async_trait::async_trait]
    impl Provider for TwoRoundProvider {
        fn model(&self) -> &str {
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
        ) -> anyhow::Result<crate::provider::ProviderEventStream> {
            let request = self.requests.fetch_add(1, Ordering::SeqCst);
            let signals = if request == 0 {
                vec![
                    ProviderSignal::TextDelta("I will inspect the tools.".to_owned()),
                    ProviderSignal::Completed {
                        reason: CompletedReason::NeedCall,
                        usage: None,
                    },
                ]
            } else {
                vec![
                    ProviderSignal::TextDelta("The available ".to_owned()),
                    ProviderSignal::TextDelta("tools are ...".to_owned()),
                    ProviderSignal::Completed {
                        reason: CompletedReason::Final,
                        usage: None,
                    },
                ]
            };

            Ok(Box::pin(stream::iter(signals.into_iter().map(Ok))))
        }
    }

    #[async_trait::async_trait]
    impl Provider for FailingProvider {
        fn model(&self) -> &str {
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
        ) -> anyhow::Result<crate::provider::ProviderEventStream> {
            Err(anyhow::anyhow!("upstream boom"))
        }
    }

    async fn run_headless_session<P: Provider>(
        provider: P,
        prompt: &str,
        archive_dir: Option<PathBuf>,
    ) -> anyhow::Result<String> {
        let kernel = Kernel::new();
        let root = kernel.root_ctx();

        let (command_tx, command_rx) = mpsc::channel::<AgentCommand>(8);
        let (start_tx, start_rx) = oneshot::channel();

        root.provide(Arc::new(ToolSink::new())).await;
        root.provide(Arc::new(LoopCommands(Arc::new(tokio::sync::Mutex::new(
            Some(command_rx),
        )))))
        .await;
        root.provide(Arc::new(LoopStart(Arc::new(tokio::sync::Mutex::new(
            Some(start_rx),
        )))))
        .await;

        let loop_fiber = root.register(AgentLoopPlugin::new(
            provider,
            LoopParams {
                context_window: 100_000,
                auto_compact_token_limit: usize::MAX,
                tool_summary_turn_interval: NonZeroUsize::new(1).unwrap(),
                rebroadcast_on_start: false,
                archive: false,
                archive_dir,
            },
            Box::new(|_agent| Box::pin(async { Ok(()) })),
        ));
        loop_fiber.wait_ready().await?;

        let done_rx = loop_fiber
            .ctx()
            .get::<LoopDone>()
            .expect("done slot published")
            .0
            .lock()
            .await
            .take()
            .expect("done receiver");

        let headless_fiber = root.register(HeadlessPlugin::new(command_tx, prompt));
        headless_fiber.wait_ready().await?;

        let result_rx = headless_fiber
            .ctx()
            .get::<HeadlessResult>()
            .expect("headless result published")
            .0
            .lock()
            .await
            .take()
            .expect("headless result receiver");

        start_tx.send(()).ok();

        let response = result_rx.await?;
        let done = done_rx.await?;
        kernel.dispose().await;

        done?;
        response
    }

    #[tokio::test]
    async fn only_the_last_provider_response_is_returned() {
        let response = run_headless_session(
            TwoRoundProvider {
                requests: AtomicUsize::new(0),
            },
            "What tools can you use?",
            None,
        )
        .await
        .unwrap();

        assert_eq!(response, "The available tools are ...");
    }

    #[tokio::test]
    async fn a_headless_turn_does_not_create_an_archive() {
        let archive = TempArchive::new();

        run_headless_session(
            TwoRoundProvider {
                requests: AtomicUsize::new(0),
            },
            "What tools can you use?",
            Some(archive.path.clone()),
        )
        .await
        .unwrap();

        assert!(!archive.path.exists());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_turn_propagates_its_error() {
        let error = run_headless_session(FailingProvider, "fail please", None)
            .await
            .expect_err("a failed provider turn must fail headless mode");

        assert!(
            error.to_string().contains("upstream boom"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn stays_pending_without_view_events() {
        let kernel = Kernel::new();
        let root = kernel.root_ctx();

        let (command_tx, _command_rx) = mpsc::channel(1);
        let fiber = root.register(HeadlessPlugin::new(command_tx, "hi"));

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(fiber.state(), chorda::State::Pending);

        kernel.dispose().await;
        assert!(fiber.wait_ready().await.is_err());
    }
}

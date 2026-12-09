//! The TUI as a chorda plugin.
//!
//! [`TuiPlugin`] is the frontend as a kernel fiber: it waits for the loop
//! plugin to publish the view events and session info (so its subscription is
//! in place before the loop ever broadcasts), takes ownership of the command
//! channel and the ask bridge, and starts the terminal app on a dedicated
//! thread. Its exit status lands in the [`UiDone`] slot for the host to
//! await, mirroring the loop plugin's [`LoopDone`].

use std::sync::Arc;

use chorda::{Ctx, Dependency, Plugin, ServiceKey};
use h_core::{
    event::AgentCommand,
    interaction::Request,
    loop_plugin::{SessionInfo, ViewEvents},
};
use h_subagent::SubagentManagerService;
use tokio::sync::{Mutex, mpsc, oneshot};

/// The TUI app's exit status. The host takes the receiver out of the slot and
/// awaits it — `Ok` on a clean quit, `Err` when the terminal app failed.
pub struct UiDone(pub Arc<Mutex<Option<oneshot::Receiver<anyhow::Result<()>>>>>);

/// The interactive terminal frontend, spawned and tracked by the kernel.
pub struct TuiPlugin {
    commands: Mutex<Option<mpsc::Sender<AgentCommand>>>,
    requests: Mutex<Option<mpsc::Receiver<Request>>>,
}

impl TuiPlugin {
    /// Wires the plugin to the session's command channel and ask bridge. The
    /// plugin takes ownership of both, so the loop ends when the user quits.
    pub fn new(commands: mpsc::Sender<AgentCommand>, requests: mpsc::Receiver<Request>) -> Self {
        Self {
            commands: Mutex::new(Some(commands)),
            requests: Mutex::new(Some(requests)),
        }
    }
}

#[chorda::async_trait]
impl Plugin for TuiPlugin {
    fn name(&self) -> &str {
        "h-tui"
    }

    fn inject(&self) -> Vec<Dependency> {
        vec![
            ServiceKey::of::<ViewEvents>().into(),
            ServiceKey::of::<SessionInfo>().into(),
            Dependency::soft(ServiceKey::of::<SubagentManagerService>()),
        ]
    }

    fn provides(&self) -> Vec<ServiceKey> {
        vec![ServiceKey::of::<UiDone>()]
    }

    async fn apply(&self, ctx: Ctx) -> anyhow::Result<()> {
        let (Some(view), Some(info)) = (ctx.get::<ViewEvents>(), ctx.get::<SessionInfo>()) else {
            anyhow::bail!("the TUI needs the view events and session info services");
        };

        let (Some(commands), Some(requests)) = (
            self.commands.lock().await.take(),
            self.requests.lock().await.take(),
        ) else {
            anyhow::bail!("the TUI plugin was already started");
        };

        let (ui_tx, ui_rx) = oneshot::channel();

        ctx.provide(Arc::new(UiDone(Arc::new(Mutex::new(Some(ui_rx))))))
            .await;

        // Subscribed during setup, before the host fires the start signal, so
        // the banner and any replay land in a live channel.
        let events = view.0.subscribe();
        let (prompts, context_window) = (info.prompts.clone(), info.context_window);
        let subagents = ctx
            .get::<SubagentManagerService>()
            .map(|service| Arc::clone(&service.0));

        // The app is a single-threaded terminal loop — ratatui_textarea's
        // internal caches are !Sync, so its future can never cross threads —
        // and a TUI owns its thread the way any event loop does. It runs on a
        // dedicated thread with a matching current-thread runtime; the done
        // slot carries the exit status back, and the thread ends when the
        // user quits.
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("the TUI runtime builds");

            let result = runtime.block_on(crate::app::run(
                commands,
                events,
                requests,
                prompts,
                context_window,
                subagents,
            ));

            ui_tx.send(result).ok();
        });

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chorda::Kernel;

    #[tokio::test]
    async fn stays_pending_without_the_loop_services() {
        let kernel = Kernel::new();
        let root = kernel.root_ctx();

        let tui = root.register(TuiPlugin::new(mpsc::channel(1).0, mpsc::channel(1).1));

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        assert_eq!(tui.state(), chorda::State::Pending);

        kernel.dispose().await;

        assert!(tui.wait_ready().await.is_err());
    }
}

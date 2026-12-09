//! `SubagentPlugin`: chorda plugin wiring depth-1 subagent management tools,
//! system guidance, live failure/completion notification injection, and session
//! lifecycle cleanup.

use std::sync::Arc;

use chorda::{Ctx, Dependency, Plugin, ServiceKey};
use h_core::{
    context::Message,
    model::LlmService,
    pipeline::{
        AgentPreRequest, AgentSessionBound, AgentSessionClosed, AgentTurnFinished, AgentTurnStarted,
    },
    plugin::PromptSink,
    tool::ToolSink,
};

use crate::{
    manager::{SubagentManager, SubagentManagerService},
    tools::{
        SubagentKillPresenter, SubagentKillTool, SubagentSendPresenter, SubagentSendTool,
        SubagentSpawnPresenter, SubagentSpawnTool, SubagentStatusPresenter, SubagentStatusTool,
        SubagentWaitPresenter, SubagentWaitTool,
    },
};

pub const SUBAGENT_POLICY_PROMPT: &str = "\
<subagents>
You can delegate parallel or context-heavy subtasks (codebase exploration, code review, isolated implementation, log analysis) to depth-1 background subagents using the `subagent_*` tools:
- `subagent_spawn(name, prompt, tools?, model?, reasoning_effort?, max_requests?)`: starts a subagent asynchronously in an isolated context and returns its `id` immediately. Grant only the tools it actually needs (defaults to `[\"read_file\", \"grep\"]`; `ask`, `subagent_*`, and `tool_expand` cannot be delegated). By default there is no step/request limit; only set `max_requests` if you explicitly want a hard budget. Spawn independent subagents in parallel when helpful, but keep the fan-out proportional: every subagent runs its own model stream and multiplies cost, so spawn only the workers the task actually needs.
- `subagent_status(id?)`: inspect live progress, recent tool activity, token usage, final output, or errors without blocking.
- `subagent_wait(ids?, wait_for?, timeout_secs?)`: wait for `\"any\"` or `\"all\"` subagents; returns early immediately if any watched subagent enters `error` during the wait (an error that predates the call does not short-circuit it), and reports `reason=\"removed\"` if a watched subagent is killed meanwhile.
- `subagent_send(id, message)`: continue an idle/errored subagent with its preserved context.
- `subagent_kill(id)`: cancel and remove a finished, stuck, or unwanted subagent (`\"all\"` clears all).

Subagents are strictly depth-1 (they cannot spawn further subagents). When a background subagent finishes or errors, you will receive a `<subagent_notifications>` update automatically; inspect or recover promptly if any subagent errors, and clean up finished subagents with `subagent_kill` once their results are no longer needed.
</subagents>";

#[derive(Clone, Default)]
pub struct SubagentPlugin;

#[chorda::async_trait]
impl Plugin for SubagentPlugin {
    fn name(&self) -> &str {
        "h-subagent"
    }

    fn inject(&self) -> Vec<Dependency> {
        vec![
            ServiceKey::of::<ToolSink>().into(),
            ServiceKey::of::<PromptSink>().into(),
            Dependency::soft(ServiceKey::of::<LlmService>()),
        ]
    }

    /// Declared up front, before the optional `LlmService` is known. chorda
    /// treats an unfulfilled declaration as harmless — plugins that inject
    /// `SubagentManagerService` start anyway and read `None` — so the
    /// declaration only orders dependents behind this plugin's start. Which is
    /// also why a profile without a model logs `subagent.plugin.disabled` and
    /// then provides nothing: the tools are simply absent rather than broken.
    fn provides(&self) -> Vec<ServiceKey> {
        vec![ServiceKey::of::<SubagentManagerService>()]
    }

    async fn apply(&self, ctx: Ctx) -> anyhow::Result<()> {
        let (Some(tools), Some(prompts)) = (ctx.get::<ToolSink>(), ctx.get::<PromptSink>()) else {
            anyhow::bail!("h-subagent needs the tool sink and prompt sink services");
        };

        let Some(llm) = ctx.get::<LlmService>() else {
            tracing::warn!(
                event = "subagent.plugin.disabled",
                reason = "missing_llm_service"
            );
            return Ok(());
        };

        let catalog = tools.catalog();
        let manager = SubagentManager::new(catalog, (*llm).clone(), ctx.clone());

        prompts.push(SUBAGENT_POLICY_PROMPT);

        tools.push_with_presenter(
            SubagentSpawnTool::new(Arc::clone(&manager)),
            SubagentSpawnPresenter,
        );
        tools.push_with_presenter(
            SubagentStatusTool::new(Arc::clone(&manager)),
            SubagentStatusPresenter,
        );
        tools.push_with_presenter(
            SubagentWaitTool::new(Arc::clone(&manager)),
            SubagentWaitPresenter,
        );
        tools.push_with_presenter(
            SubagentSendTool::new(Arc::clone(&manager)),
            SubagentSendPresenter,
        );
        tools.push_with_presenter(
            SubagentKillTool::new(Arc::clone(&manager)),
            SubagentKillPresenter,
        );

        // Inject any undelivered subagent completion/error notifications right
        // before the main agent's next model request while a turn is active.
        let req_mgr = Arc::clone(&manager);
        ctx.middleware::<AgentPreRequest, _, _>(move |mut messages, next| {
            let mgr = Arc::clone(&req_mgr);
            async move {
                if let Some(block) = mgr.drain_notification_block() {
                    messages.push(Message::User(block.into()));
                }
                next.run(messages).await
            }
        });

        let start_mgr = Arc::clone(&manager);
        ctx.on::<AgentTurnStarted, _, _>(move |_| {
            let mgr = Arc::clone(&start_mgr);
            async move {
                mgr.set_main_turn_active(true);
            }
        });

        let finish_mgr = Arc::clone(&manager);
        ctx.on::<AgentTurnFinished, _, _>(move |_| {
            let mgr = Arc::clone(&finish_mgr);
            async move {
                mgr.set_main_turn_active(false);
            }
        });

        let bound_mgr = Arc::clone(&manager);
        ctx.on::<AgentSessionBound, _, _>(move |event| {
            let mgr = Arc::clone(&bound_mgr);
            async move {
                mgr.bind_session(event.0.session_id);
            }
        });

        let close_mgr = Arc::clone(&manager);
        ctx.on::<AgentSessionClosed, _, _>(move |_| {
            let mgr = Arc::clone(&close_mgr);
            async move {
                mgr.clear_all();
            }
        });

        ctx.provide(Arc::new(SubagentManagerService(manager))).await;

        tracing::info!(event = "subagent.plugin.ready");
        Ok(())
    }
}

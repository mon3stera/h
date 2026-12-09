use std::{io::Write, sync::Arc};

use chorda::Kernel;
use clap::Parser;
use h_core::{
    agent::Agent,
    event::{AgentCommand, AgentViewEvent},
    headless::{HeadlessPlugin, HeadlessResult},
    interaction::{Bridge, Request},
    loop_plugin::{
        AgentLoopPlugin, LoopBootstrap, LoopCommandSender, LoopCommands, LoopParams, LoopStart,
        SessionInfo,
    },
    model::{
        LlmService, ModelLlmRuntime,
        anthropic::{AnthropicModel, AnthropicModelConfig},
        openai::{OpenAIModel, OpenAIModelConfig, supports_prompt_cache_key},
    },
    plugin::{
        CoreToolsPlugin, HarnessPromptPlugin, InstructionsPlugin, PromptSink, SkillsPlugin,
        WorkspacePlugin,
    },
    tool::ToolSink,
};
use tokio::sync::{mpsc, oneshot};

mod bootstrap;
mod cli;
mod config;
mod logger;
mod model;
mod serve;

use bootstrap::Bootstrap;
use config::{Config, ProfileConfig};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _logging_guard = logger::init(".h")?;
    tracing::info!(event = "app.starting");

    let mut args = cli::Args::parse();

    if let Some(command) = args.command.take() {
        return match command {
            cli::Command::Serve(serve_args) => serve::run(serve_args).await,
            cli::Command::Dream(dream_args) => run_dream(dream_args).await,
        };
    }

    let (prompt, bootstrap) = (args.prompt.take(), Bootstrap::from(args.instruction.take()));

    if let Some(prompt) = prompt {
        return run_prompt(prompt, args.profile.as_deref(), bootstrap).await;
    }

    let profile = args.profile.as_deref();

    match cli::resolve_session(&args).await? {
        cli::Session::New => main_loop(None, profile, bootstrap).await,
        cli::Session::Resume(id) => main_loop(Some(id), profile, Bootstrap::Default).await,
        cli::Session::Quit => {
            tracing::info!(event = "app.exited_without_session");
            Ok(())
        }
    }
}

/// Runs one session to completion. `id` names an archived session to pick up
/// where it left off; `None` starts a fresh one. `profile` is the `--profile`
/// override; when resuming it selects whose upstream the archived session must
/// match, so both the picker and the replay validation use it.
async fn main_loop(
    id: Option<String>,
    profile: Option<&str>,
    bootstrap: Bootstrap,
) -> anyhow::Result<()> {
    let SessionHandles {
        kernel,
        done_rx,
        frontend,
        ..
    } = build_session(id.as_deref(), profile, bootstrap, Frontend::Tui).await?;

    let SessionFrontend::Tui { ui_rx } = frontend else {
        unreachable!("the TUI frontend was requested");
    };

    tracing::info!(event = "app.ready", mode = "interactive");

    // Quitting the TUI drops the command channel, so the loop is either done
    // or finishing the turn it was in the middle of; the done slot then
    // carries the archive result. Disposing afterwards reclaims the rest.
    let worker = tokio::spawn(async move {
        let archived = match done_rx.await {
            Ok(result) => result,
            Err(error) => Err(anyhow::anyhow!(error.to_string())),
        };

        kernel.dispose().await;

        archived
    });

    // The TUI plugin reports the app's exit status through its done slot.
    let ui = match ui_rx.await {
        Ok(result) => result,
        Err(error) => Err(anyhow::anyhow!(error.to_string())),
    };

    tracing::info!(event = "app.ui.closed");

    let worker = worker.await;

    ui?;
    worker??;

    tracing::info!(event = "app.archived");
    Ok(())
}

async fn run_prompt(
    prompt: String,
    profile: Option<&str>,
    bootstrap: Bootstrap,
) -> anyhow::Result<()> {
    let SessionHandles {
        kernel,
        done_rx,
        frontend,
        ..
    } = build_session(None, profile, bootstrap, Frontend::Headless(prompt)).await?;

    let SessionFrontend::Headless { result_rx } = frontend else {
        unreachable!("the headless frontend was requested");
    };

    tracing::info!(event = "app.ready", mode = "headless");

    let response = match result_rx.await {
        Ok(result) => result,
        Err(error) => Err(anyhow::anyhow!(error.to_string())),
    };
    let done = match done_rx.await {
        Ok(result) => result,
        Err(error) => Err(anyhow::anyhow!(error.to_string())),
    };

    kernel.dispose().await;

    // Surface an early loop error (e.g., initialization failure) before the
    // headless frontend's downstream "loop exited" error.
    done?;
    let response = response?;

    let mut stdout = std::io::stdout().lock();
    stdout.write_all(response.as_bytes())?;
    if !response.is_empty() && !response.ends_with('\n') {
        stdout.write_all(b"\n")?;
    }
    stdout.flush()?;

    tracing::info!(event = "app.headless.completed");
    Ok(())
}

async fn run_dream(args: cli::DreamArgs) -> anyhow::Result<()> {
    let SelectedProfile {
        llm_service,
        magic_context_config,
        ..
    } = select_profile(args.profile.as_deref()).await?;

    let db = h_magic_context::Db::open(magic_context_config.memory.resolved_db_path())?;
    let recall =
        h_magic_context::RecallEngine::new(db.clone(), magic_context_config.memory.clone())?;
    let runner = h_magic_context::dreamer::DreamerRunner::new(
        db,
        recall,
        llm_service,
        magic_context_config.memory.dreamer,
    );

    let reports = match args.session {
        Some(session_id) => {
            let cwd = std::env::current_dir()?;
            let scope_path = h_magic_context::scope::resolve_scope_path(&cwd)?;
            vec![runner.dream_session(&session_id, &scope_path).await?]
        }
        None => runner.sweep_idle_sessions(false).await?,
    };

    let mut stdout = std::io::stdout().lock();
    if reports.is_empty() {
        writeln!(stdout, "No pending sessions to dream.")?;
    } else {
        for report in reports {
            match report.skipped_reason {
                Some(reason) => writeln!(stdout, "[{}] skipped ({reason})", report.session_id)?,
                None => writeln!(stdout, "[{}] {}", report.session_id, report.summary)?,
            }
        }
    }
    stdout.flush()?;
    Ok(())
}

/// The provider and loop parameters selected from the configuration, before
/// any kernel exists.
struct SelectedProfile {
    provider: model::Client,
    llm_service: LlmService,
    context_window: usize,
    auto_compact_token_limit: usize,
    tool_summary_turn_interval: std::num::NonZeroUsize,
    mcp_config: h_mcp::Config,
    magic_context_config: h_magic_context::MagicContextConfig,
}

async fn select_profile(profile: Option<&str>) -> anyhow::Result<SelectedProfile> {
    let mut config = Config::load().await?;
    config.select(profile)?;
    let aux_model = config.compact_model().map(str::to_owned);

    let (provider, llm_service, provider_name) = match config.profile() {
        ProfileConfig::OpenAI(openai) => {
            let mut openai_config = OpenAIModelConfig::new(
                openai.base_url(),
                openai.bearer_token(),
                config.model(),
                config.reasoning_effort(),
            );
            if let Some(key) = prompt_cache_key(&config) {
                openai_config = openai_config.with_prompt_cache_key(key);
            }
            if let Some(compact_model) = config.compact_model() {
                openai_config = openai_config.with_compact_model(compact_model);
            }

            let runtime_model =
                model::Client::OpenAI(OpenAIModel::from_config(openai_config.clone()));
            (
                model::Client::OpenAI(OpenAIModel::from_config(openai_config)),
                LlmService(Arc::new(
                    ModelLlmRuntime::new(runtime_model).with_aux_model(aux_model),
                )),
                openai.name().to_owned(),
            )
        }
        ProfileConfig::Anthropic(anthropic) => {
            let mut anthropic_config = AnthropicModelConfig::new(
                anthropic.base_url(),
                anthropic.api_key().map(str::to_owned),
                anthropic.auth_token().map(str::to_owned),
                config.model(),
                config.reasoning_effort(),
            );
            if let Some(compact_model) = config.compact_model() {
                anthropic_config = anthropic_config.with_compact_model(compact_model);
            }

            let runtime_model =
                model::Client::Anthropic(AnthropicModel::from_config(anthropic_config.clone())?);
            (
                model::Client::Anthropic(AnthropicModel::from_config(anthropic_config)?),
                LlmService(Arc::new(
                    ModelLlmRuntime::new(runtime_model).with_aux_model(aux_model),
                )),
                anthropic.name().to_owned(),
            )
        }
    };

    let selected = SelectedProfile {
        provider,
        llm_service,
        context_window: config.context_window(),
        auto_compact_token_limit: config.auto_compact_token_limit(),
        tool_summary_turn_interval: config.tool_summary_turn_interval(),
        mcp_config: config.mcp().clone(),
        magic_context_config: config.magic_context(),
    };

    tracing::info!(
        event = "config.loaded",
        profile_id = config.profile_id(),
        profile_name = provider_name,
        model = config.model(),
        compact_model = config.compact_model(),
        context_window = selected.context_window,
        auto_compact_token_limit = selected.auto_compact_token_limit,
        tool_summary_turn_interval = selected.tool_summary_turn_interval.get(),
    );

    // The provider owns its copied credential now; do not keep a second copy
    // in the parsed configuration for the lifetime of the session.
    drop(config);

    Ok(selected)
}

/// What the tool kernel hands back to its host.
struct ToolKernel {
    kernel: Kernel,
    prompts: PromptSink,
}

/// One kernel with the session plugins running: the sinks, bridge, and MCP
/// configuration provided, core/memory/MCP plugins ready, and — when
/// `default_prompts` is true — the built-in startup prompt plugins ready too.
/// Tools land in the [`ToolSink`], prompt fragments in the [`PromptSink`].
async fn build_tool_kernel(
    bridge: Bridge,
    mcp_config: h_mcp::Config,
    magic_context_config: h_magic_context::MagicContextConfig,
    llm_service: LlmService,
    default_prompts: bool,
) -> anyhow::Result<ToolKernel> {
    let kernel = Kernel::new();
    let root = kernel.root_ctx();
    let sink = ToolSink::new();
    let prompts = PromptSink::new();

    root.provide(Arc::new(sink)).await;
    root.provide(Arc::new(prompts.clone())).await;
    root.provide(Arc::new(bridge)).await;
    root.provide(Arc::new(mcp_config)).await;
    root.provide(Arc::new(llm_service)).await;

    // Tool and prompt plugins contribute into their sinks; the MCP plugin also
    // starts its servers. A failing plugin fails its fiber; disposal closes
    // whatever the earlier plugins already started.
    let mut fibers = vec![
        root.register(CoreToolsPlugin),
        root.register(h_magic_context::MagicContextPlugin::new(
            magic_context_config,
        )),
        root.register(h_mcp::McpPlugin),
        root.register(h_subagent::SubagentPlugin),
    ];

    if default_prompts {
        let harness = match HarnessPromptPlugin::current_exe() {
            Ok(plugin) => plugin,
            Err(error) => {
                kernel.dispose().await;
                return Err(error);
            }
        };

        fibers.push(root.register(harness));
        fibers.push(root.register(InstructionsPlugin));
        fibers.push(root.register(SkillsPlugin));
        fibers.push(root.register(WorkspacePlugin));
    }

    for fiber in &fibers {
        if let Err(error) = fiber.wait_ready().await {
            kernel.dispose().await;
            return Err(error);
        }
    }

    tracing::info!(event = "agent.plugins.ready");

    Ok(ToolKernel { kernel, prompts })
}

/// Which frontend a session assembles for.
pub(crate) enum Frontend {
    /// The interactive terminal UI, running as a kernel plugin.
    Tui,
    /// A serve protocol session, driven by a remote client.
    Serve,
    /// A single-prompt non-interactive run, running as a kernel plugin.
    Headless(String),
}

/// The frontend-specific handles a session hands its host.
pub(crate) enum SessionFrontend {
    /// The TUI plugin owns the command channel and the ask bridge; the host
    /// only awaits the app's exit status.
    Tui {
        ui_rx: oneshot::Receiver<anyhow::Result<()>>,
    },
    /// The host drives the command channel, subscribes the view events, and
    /// forwards the ask requests over the protocol.
    Serve {
        command_tx: mpsc::Sender<AgentCommand>,
        view_rx: mpsc::UnboundedReceiver<AgentViewEvent>,
        interaction_rx: mpsc::Receiver<Request>,
    },
    /// The headless plugin submits one prompt and returns its final text reply.
    Headless {
        result_rx: oneshot::Receiver<anyhow::Result<String>>,
    },
}

/// What an assembled session hands its host. The loop itself runs inside the
/// kernel's agent-loop plugin; the done slot resolves with the archive result
/// after the session's command channel closed.
pub(crate) struct SessionHandles {
    pub kernel: Kernel,
    pub context_window: usize,
    pub session_id: String,
    pub done_rx: oneshot::Receiver<anyhow::Result<()>>,
    pub frontend: SessionFrontend,
}

/// Assembles one interactive session: the tool kernel plus the agent-loop
/// plugin, ready to run. The view events are subscribed before the start
/// signal fires, so nothing the loop broadcasts is lost.
pub(crate) async fn build_session(
    id: Option<&str>,
    profile: Option<&str>,
    bootstrap: Bootstrap,
    frontend: Frontend,
) -> anyhow::Result<SessionHandles> {
    let (bridge, interaction_rx) = Bridge::new();

    let SelectedProfile {
        provider,
        llm_service,
        context_window,
        auto_compact_token_limit,
        tool_summary_turn_interval,
        mcp_config,
        magic_context_config,
    } = select_profile(profile).await?;

    let default_prompts = id.is_none() && matches!(bootstrap, Bootstrap::Default);
    let ToolKernel { kernel, prompts } = build_tool_kernel(
        bridge,
        mcp_config,
        magic_context_config,
        llm_service,
        default_prompts,
    )
    .await?;

    let (command_tx, command_rx) = mpsc::channel::<AgentCommand>(8);
    let (start_tx, start_rx) = oneshot::channel();
    let rebroadcast_on_start = id.is_some();
    let archive = !matches!(frontend, Frontend::Headless(_));
    let id = id.map(str::to_owned);

    let root = kernel.root_ctx();

    root.provide(Arc::new(LoopCommandSender::from_sender(&command_tx)))
        .await;
    root.provide(Arc::new(LoopCommands(Arc::new(tokio::sync::Mutex::new(
        Some(command_rx),
    )))))
    .await;
    root.provide(Arc::new(LoopStart(Arc::new(tokio::sync::Mutex::new(
        Some(start_rx),
    )))))
    .await;

    let report_context_breakdown = matches!(frontend, Frontend::Tui);
    let bootstrap_fn: LoopBootstrap<model::Client> = Box::new(move |agent| {
        agent.with_context_breakdown(report_context_breakdown);
        Box::pin(bootstrap_agent(agent, prompts, id, bootstrap))
    });

    let loop_fiber = root.register(AgentLoopPlugin::new(
        provider,
        LoopParams {
            context_window,
            auto_compact_token_limit,
            tool_summary_turn_interval,
            rebroadcast_on_start,
            archive,
            archive_dir: None,
        },
        bootstrap_fn,
    ));

    if let Err(error) = loop_fiber.wait_ready().await {
        kernel.dispose().await;
        return Err(error);
    }

    // The loop plugin publishes its services in its own realm; read them
    // through the registering fiber's lens.
    let lens = loop_fiber.ctx();

    let info = lens
        .get::<SessionInfo>()
        .ok_or_else(|| anyhow::anyhow!("the loop plugin did not publish the session info"))?;
    let view_events = lens
        .get::<h_core::loop_plugin::ViewEvents>()
        .ok_or_else(|| anyhow::anyhow!("the loop plugin did not publish the view events"))?;
    let done = lens
        .get::<h_core::loop_plugin::LoopDone>()
        .ok_or_else(|| anyhow::anyhow!("the loop plugin did not publish the done slot"))?;

    let session_id = info.session_id.clone();

    let done_rx = done
        .0
        .lock()
        .await
        .take()
        .ok_or_else(|| anyhow::anyhow!("the loop completion slot is missing"))?;

    // The frontend plugin starts only after the loop is ready, so a failing
    // session errors out before the TUI ever takes over the terminal.
    let frontend = match frontend {
        Frontend::Tui => {
            let tui = root.register(h_tui::TuiPlugin::new(command_tx, interaction_rx));

            if let Err(error) = tui.wait_ready().await {
                kernel.dispose().await;
                return Err(error);
            }

            let tui_lens = tui.ctx();
            let ui = tui_lens
                .get::<h_tui::UiDone>()
                .ok_or_else(|| anyhow::anyhow!("the TUI plugin did not publish its done slot"))?;

            let ui_rx =
                ui.0.lock()
                    .await
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("the TUI done slot is missing"))?;

            SessionFrontend::Tui { ui_rx }
        }
        Frontend::Serve => SessionFrontend::Serve {
            command_tx,
            view_rx: view_events.0.subscribe(),
            interaction_rx,
        },
        Frontend::Headless(prompt) => {
            // Headless runs cannot answer interactive ask prompts; dropping the
            // receiver makes the ask tool fail fast if the model invokes it.
            drop(interaction_rx);

            let headless = root.register(HeadlessPlugin::new(command_tx, prompt));

            if let Err(error) = headless.wait_ready().await {
                kernel.dispose().await;
                return Err(error);
            }

            let result = headless.ctx().get::<HeadlessResult>().ok_or_else(|| {
                anyhow::anyhow!("the headless plugin did not publish its result slot")
            })?;

            let result_rx = result
                .0
                .lock()
                .await
                .take()
                .ok_or_else(|| anyhow::anyhow!("the headless result slot is missing"))?;

            SessionFrontend::Headless { result_rx }
        }
    };

    // Every frontend is wired; the loop may now initialize and run.
    start_tx.send(()).ok();

    Ok(SessionHandles {
        kernel,
        context_window,
        session_id,
        done_rx,
        frontend,
    })
}

/// The session bootstrap: resume, or seed the system prompt from the
/// plugin-contributed fragments, global prompts, skills, and the workspace.
async fn bootstrap_agent(
    agent: &mut Agent<model::Client>,
    prompts: PromptSink,
    id: Option<String>,
    bootstrap: Bootstrap,
) -> anyhow::Result<()> {
    match (id, bootstrap) {
        // A resumed context already carries the system messages the original
        // session was built with, so injecting them again would duplicate them.
        (Some(id), Bootstrap::Default) => {
            agent.resume(id).await?;
        }
        (Some(_), Bootstrap::Instruction(_)) => {
            anyhow::bail!("an instruction bootstrap cannot resume an archived session")
        }
        (None, Bootstrap::Default) => {
            // Every default prompt source (harness, instructions, skills,
            // memory/plugins, workspace) contributed to the PromptSink in its
            // canonical slot; compose emits them in deterministic cache-safe
            // order.
            for message in prompts.compose() {
                agent.with_system_prompt(message);
            }
        }
        (None, Bootstrap::Instruction(instruction)) => {
            agent.with_system_prompt(instruction);
        }
    }

    Ok(())
}

/// A stable routing key for prompt caching, when the selected model supports
/// it. Stable across `h` runs for the same profile, model, upstream, and
/// workspace, so requests sharing the stable system prefix keep hitting the
/// same cache. `None` for models that reject the field.
fn prompt_cache_key(config: &Config) -> Option<String> {
    let model = config.model();
    if !supports_prompt_cache_key(model) {
        return None;
    }

    let cwd = std::env::current_dir()
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();

    Some(format!(
        "h:{profile}:{model}:{base:016x}:{cwd:016x}",
        profile = config.profile_id(),
        base = stable_hash(config.identity().base_url.as_str()),
        cwd = stable_hash(&cwd),
    ))
}

/// FNV-1a 64-bit. Stable across Rust releases (unlike `DefaultHasher`, whose
/// algorithm is unspecified and may change between versions), which matters
/// because the cache key must stay identical between `h` builds. Not a
/// security boundary: it only keeps the workspace path out of the routing key.
fn stable_hash(value: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_hash_is_deterministic() {
        assert_eq!(stable_hash("same input"), stable_hash("same input"));
        assert_ne!(stable_hash("input a"), stable_hash("input b"));
    }
}

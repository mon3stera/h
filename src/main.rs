use std::{io::Write, sync::Arc};

use clap::Parser;
use h_core::{
    agent::Agent,
    event::AgentCommand,
    interaction::Bridge,
    provider::{
        anthropic::{AnthropicProvider, AnthropicProviderConfig},
        openai::{OpenAIProvider, OpenAIProviderConfig, supports_prompt_cache_key},
    },
};
use h_memory::Store as MemoryStore;
use nodus::Kernel;
use tokio::sync::mpsc;

mod bootstrap;
mod cli;
mod config;
mod logger;
mod provider;
mod serve;

use bootstrap::Bootstrap;
use config::{Config, ProfileConfig};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _logging_guard = logger::init(".h")?;
    tracing::info!(event = "app.starting");

    let mut args = cli::Args::parse();

    if let Some(cli::Command::Serve(serve_args)) = args.command.take() {
        return serve::run(serve_args).await;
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
    let (bridge, interaction_rx) = Bridge::new();
    let (mut agent, context_window, kernel) =
        build_agent(id.as_deref(), profile, bootstrap, bridge).await?;
    let bus_rx = agent.subscribe_view();

    agent.initialize()?;

    // After `initialize`, so the banner is on screen before the history under it.
    if id.is_some() {
        agent.rebroadcast_all_view();
    }

    // Taken before the agent moves into the worker: a resumed session's prompts
    // seed the prompt box so they can be recalled.
    let history = agent.prompts();

    let (commands, command_rx) = mpsc::channel::<AgentCommand>(8);

    tracing::info!(event = "app.ready", mode = "interactive");

    let worker = tokio::spawn(async move {
        agent.run(command_rx).await;

        let archived = agent.archive().await;
        if let Err(error) = &archived {
            tracing::error!(
                event = "agent.archive.failed",
                operation = "archive",
                error_class = "archive_error",
                error = error.to_string(),
            );
        }

        archived
    });

    let ui = h_tui::app::run(commands, bus_rx, interaction_rx, history, context_window).await;

    tracing::info!(event = "app.ui.closed");

    // Quitting the UI dropped the last command sender, so the worker is either
    // done or finishing the turn it was in the middle of. Wait for it, both to
    // let that turn land in the archive and to surface a failed write.
    let worker = worker.await;
    kernel.dispose().await;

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
    let (bridge, interaction_rx) = Bridge::new();
    drop(interaction_rx);

    let (agent, _, kernel) = build_agent(None, profile, bootstrap, bridge).await?;

    tracing::info!(event = "app.ready", mode = "headless");

    let response = h_core::headless::run(agent, prompt).await;
    kernel.dispose().await;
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

/// Builds a session up to, but not including, provider initialization. Callers
/// can subscribe to the event stream they need before initialization emits its
/// first events. The returned [`nodus::Kernel`] owns the plugin-managed
/// resources (MCP servers today); disposing it is the session teardown.
pub(crate) async fn build_agent(
    id: Option<&str>,
    profile: Option<&str>,
    bootstrap: Bootstrap,
    bridge: Bridge,
) -> anyhow::Result<(Agent<provider::Client>, usize, Kernel)> {
    let mut config = Config::load().await?;
    config.select(profile)?;
    let (provider, provider_name) = match config.profile() {
        ProfileConfig::OpenAI(openai) => {
            let mut openai_config = OpenAIProviderConfig::new(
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

            (
                provider::Client::OpenAI(OpenAIProvider::from_config(openai_config)),
                openai.name().to_owned(),
            )
        }
        ProfileConfig::Anthropic(anthropic) => {
            let mut anthropic_config = AnthropicProviderConfig::new(
                anthropic.base_url(),
                anthropic.api_key().map(str::to_owned),
                anthropic.auth_token().map(str::to_owned),
                config.model(),
                config.reasoning_effort(),
            );
            if let Some(compact_model) = config.compact_model() {
                anthropic_config = anthropic_config.with_compact_model(compact_model);
            }

            (
                provider::Client::Anthropic(AnthropicProvider::from_config(anthropic_config)?),
                anthropic.name().to_owned(),
            )
        }
    };
    let (context_window, auto_compact_token_limit, tool_summary_turn_interval, mcp_config) = (
        config.context_window(),
        config.auto_compact_token_limit(),
        config.tool_summary_turn_interval(),
        config.mcp().clone(),
    );

    tracing::info!(
        event = "config.loaded",
        profile_id = config.profile_id(),
        profile_name = provider_name,
        model = config.model(),
        compact_model = config.compact_model(),
        context_window,
        auto_compact_token_limit,
        tool_summary_turn_interval = tool_summary_turn_interval.get(),
    );

    // The provider owns its copied credential now; do not keep a second copy
    // in the parsed configuration for the lifetime of the session.
    drop(config);

    let mut agent = Agent::new(provider);
    agent
        .with_auto_compact_token_limit(auto_compact_token_limit)
        .with_tool_summary_turn_interval(tool_summary_turn_interval);

    let kernel = Kernel::new();
    let root = kernel.root_ctx();
    let sink = h_core::tool::ToolSink::new();

    // Host-provided services: the tool sink plugins contribute into, the
    // interaction bridge for the ask tool, and the MCP server configuration.
    root.provide(Arc::new(sink.clone())).await;
    root.provide(Arc::new(bridge)).await;
    root.provide(Arc::new(mcp_config)).await;

    // Tool plugins contribute into the sink; the MCP plugin also starts its
    // servers. A failing plugin fails its fiber; disposal closes whatever
    // the earlier plugins already started.
    let (core, memory_plugin, mcp) = (
        root.register(h_core::plugin::CoreToolsPlugin),
        root.register(h_memory::MemoryPlugin),
        root.register(h_mcp::McpPlugin),
    );
    for fiber in [core, memory_plugin, mcp] {
        if let Err(error) = fiber.wait_ready().await {
            kernel.dispose().await;
            return Err(error);
        }
    }

    // The memory plugin provides the store; the bootstrap reads its snapshot.
    let memory = root
        .get::<MemoryStore>()
        .ok_or_else(|| anyhow::anyhow!("the memory plugin did not provide the store"))?;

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
            let snapshot = memory.snapshot().await?;
            let executable = std::env::current_exe()?;

            agent
                .with_harness_prompt(&executable)
                .with_global_prompts()
                .await?
                .with_skills()
                .await?;
            agent
                .with_system_prompt(snapshot.content)
                .with_workspace_info()
                .await?;
        }
        (None, Bootstrap::Instruction(instruction)) => {
            agent.with_system_prompt(instruction);
        }
    }

    let plugin_tools = agent.adopt_tools(&sink);
    agent.with_kernel_ctx(root.fork("agent").ctx());

    tracing::info!(event = "agent.plugins.ready", tool_count = plugin_tools);

    Ok((agent, context_window, kernel))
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

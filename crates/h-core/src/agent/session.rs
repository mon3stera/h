//! Session lifecycle: archiving and autosave, session commands, resuming
//! an archived session, and replaying the conversation onto the view.

use std::{collections::HashMap, sync::Arc};

use serde_json::Value;

use super::{Agent, NextTurn};
use crate::{
    command::Command,
    context::{Context, Message},
    event::AgentViewEvent,
    model::Model,
    pipeline::{
        AgentPluginCommand, AgentSessionBound, AgentSessionClosed, CompactOutcome,
        ContextProjectorService, PluginCommandInput, SessionBoundEvent, SessionClosedEvent,
    },
    tool::{ToolCall, ToolCallResult},
};

/// Rebuilds a tool result from the output that was persisted for the provider.
///
/// [`ToolCallResult::into_provider_output`] renders a failure as `{"error": …}`,
/// so that shape reads back as a failure. A successful output that happens to
/// look the same replays as a failure; the archive keeps nothing that could tell
/// the two apart.
pub(super) fn replayed_result(call_id: &str, output: &str) -> ToolCallResult {
    let value =
        serde_json::from_str::<Value>(output).unwrap_or_else(|_| Value::String(output.to_owned()));

    match value.get("error").and_then(Value::as_str) {
        Some(message) => ToolCallResult::failure(call_id.to_owned(), message),
        None => ToolCallResult::success(call_id.to_owned(), value),
    }
}

impl<P> Agent<P>
where
    P: Model,
{
    pub async fn archive(&mut self) -> anyhow::Result<()> {
        // Starting `h` and quitting straight away should not leave a titleless
        // row in the session picker.
        if !self.context.has_exchange() {
            tracing::info!(event = "agent.archive.skipped", reason = "no_exchange");
            return Ok(());
        }

        self.context.archive_in(&self.archive_dir).await
    }

    pub(super) async fn save_session(&mut self, trigger: &'static str) {
        if let Err(error) = self.archive().await {
            tracing::error!(
                event = "agent.archive.failed",
                operation = "autosave",
                error_class = "archive_error",
                trigger,
                error = error.to_string(),
            );
            self.view_bus.broadcast(AgentViewEvent::Err(format!(
                "Failed to save session: {error}"
            )));
        }
    }

    pub async fn run_command(&mut self, command: Command) -> anyhow::Result<()> {
        tracing::info!(event = "agent.command.started", command = command.label());

        let result = match command {
            Command::Clear => self.start_session().await,
            Command::Fork => self.fork_session().await,
            Command::Compact => match self.compact_context().await? {
                CompactOutcome::Applied { notice, .. } => {
                    self.refresh_token_count(None);
                    self.broadcast_context_breakdown();
                    self.view_bus.broadcast(match notice {
                        Some(message) => AgentViewEvent::Notice(message),
                        None => AgentViewEvent::ContextCompacted,
                    });
                    Ok(())
                }
                CompactOutcome::Empty | CompactOutcome::Scheduled => {
                    self.refresh_token_count(None);
                    self.broadcast_context_breakdown();
                    self.view_bus.broadcast(AgentViewEvent::ContextCompacted);
                    Ok(())
                }
                CompactOutcome::Unsupported | CompactOutcome::Fallback => {
                    anyhow::bail!("the current provider does not support context compaction")
                }
            },
            Command::Dream => self.dispatch_plugin_command(command).await,
            Command::Effort(effort) => {
                self.provider.set_thinking_effort(effort)?;
                self.view_bus.broadcast(AgentViewEvent::Startup {
                    model: self.provider.name().to_owned(),
                    thinking_effort: self.provider.thinking_effort().map(str::to_owned),
                });
                Ok(())
            }
        };

        match &result {
            Ok(()) => tracing::info!(event = "agent.command.completed", command = command.label()),
            Err(error) => {
                tracing::error!(
                    event = "agent.command.failed",
                    command = command.label(),
                    error_class = "command_error",
                    error = error.to_string(),
                );
                self.view_bus.broadcast(AgentViewEvent::Err(format!(
                    "Command {} failed: {error}",
                    command.label()
                )));
            }
        }

        self.view_bus
            .broadcast(AgentViewEvent::CommandFinished(command));

        result
    }

    async fn dispatch_plugin_command(&self, command: Command) -> anyhow::Result<()> {
        let handled = match &self.ctx {
            Some(ctx) => {
                ctx.waterfall::<AgentPluginCommand, _, _>(
                    PluginCommandInput {
                        session_id: self.context.id(),
                        command,
                    },
                    |_| async { Ok(false) },
                )
                .await?
            }
            None => false,
        };

        if !handled {
            anyhow::bail!("no plugin handles {}", command.label());
        }

        Ok(())
    }

    async fn start_session(&mut self) -> anyhow::Result<()> {
        self.archive().await?;
        self.context.start_session();
        if self.tool.reset_expansions() {
            let definitions = self.tool.definitions()?;
            if let Some(provider) = Arc::get_mut(&mut self.provider) {
                provider.reset_tools();
                provider.define_tools(definitions)?;
            }
        }
        self.clear_authoritative();
        self.turn = NextTurn::Continue;

        if let Some(ctx) = &self.ctx {
            ctx.emit(&AgentSessionBound(SessionBoundEvent {
                session_id: self.context.id(),
                resumed: false,
            }));
        }

        self.view_bus.broadcast(AgentViewEvent::SessionStarted);
        self.refresh_token_count(None);
        self.broadcast_context_breakdown();

        Ok(())
    }

    /// Persists and switches to a branch of the current settled conversation.
    /// The provider and tool registry stay in place, preserving expanded tools.
    async fn fork_session(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(self.archive_enabled, "forking requires session archiving");
        anyhow::ensure!(
            self.context.has_exchange(),
            "there is no conversation to fork yet"
        );
        // The command loop runs this only between turns. Never clone an open
        // response into a durable branch, even if a caller bypasses the loop.
        anyhow::ensure!(
            self.context.buf().is_empty(),
            "wait for the turn to finish before forking"
        );

        let parent_id = self.context.id();
        let fork = self.context.fork();
        let session_id = fork.id();
        self.archive().await?;
        if let Some(projector) = self
            .ctx
            .as_ref()
            .and_then(|ctx| ctx.get::<ContextProjectorService>())
        {
            projector
                .0
                .fork_session(&parent_id, &session_id, fork.histories())?;
        }
        fork.archive_in(&self.archive_dir).await?;

        self.context = fork;
        self.clear_authoritative();
        self.turn = NextTurn::Continue;

        if let Some(ctx) = &self.ctx {
            if let Err(error) = ctx
                .events()
                .parallel(&AgentSessionClosed(SessionClosedEvent {
                    session_id: parent_id.clone(),
                }))
                .await
            {
                tracing::warn!(event = "session.fork.close_observer_failed", error = %error);
            }
            // Await observers so the next turn cannot race the old organizer,
            // subagents, or the new session's initial binding.
            if let Err(error) = ctx
                .events()
                .parallel(&AgentSessionBound(SessionBoundEvent {
                    session_id: session_id.clone(),
                    resumed: true,
                }))
                .await
            {
                tracing::warn!(event = "session.fork.bind_observer_failed", error = %error);
            }
        }

        self.view_bus.broadcast(AgentViewEvent::SessionForked {
            parent_id,
            session_id,
        });
        self.refresh_token_count(None);
        self.broadcast_context_breakdown();
        Ok(())
    }

    /// What the user asked in this session, oldest first, for the prompt box to
    /// offer back on recall.
    pub fn prompts(&self) -> Vec<String> {
        self.context.prompts()
    }

    /// The id under which this session will be archived, or already was.
    pub fn session_id(&self) -> String {
        self.context.id()
    }

    pub async fn resume(&mut self, id: impl AsRef<str>) -> anyhow::Result<&mut Self> {
        let context = Context::resume_in(&self.archive_dir, id.as_ref()).await?;

        // A session belongs to the upstream that recorded it: replaying it
        // under a different protocol or provider would mangle or mislead the
        // history. Refuse unless both sides can be matched.
        let Some(current) = self.provider.identity() else {
            anyhow::bail!(
                "refusing to resume {}: the current provider does not report an upstream identity",
                id.as_ref()
            );
        };
        let Some(archived) = context.identity() else {
            anyhow::bail!(
                "refusing to resume {}: the session predates upstream identity tracking; \
                 start a new session with `h`",
                id.as_ref(),
            );
        };

        if !archived.compatible_with(&current) {
            anyhow::bail!(
                "refusing to resume {}: the session belongs to {} @ {}, but the current profile \
                 is {} @ {}; restore the original profile or start a new session with `h`",
                id.as_ref(),
                archived.protocol,
                archived.base_url,
                current.protocol,
                current.base_url,
            );
        }

        self.context = context;
        // The resumed context predates any usage report in this process. The
        // session totals ride along in the archive, so the cache statistic
        // picks up where the session left off.
        self.clear_authoritative();
        if let Some(ctx) = &self.ctx {
            ctx.emit(&AgentSessionBound(SessionBoundEvent {
                session_id: self.context.id(),
                resumed: true,
            }));
        }
        Ok(self)
    }

    /// Replays the whole conversation onto the view bus, so a resumed session
    /// opens on its history instead of a blank screen.
    ///
    /// The replay is coarser than the original: streaming granularity is gone,
    /// so each assistant message arrives as a single delta. `System` messages
    /// stay hidden, exactly as they were while live.
    pub fn rebroadcast_all_view(&self) {
        let totals = self.context.session_totals();
        if totals.input_tokens > 0 {
            self.view_bus.broadcast(AgentViewEvent::SessionUsage {
                input_tokens: totals.input_tokens,
                output_tokens: totals.output_tokens,
                cached_tokens: totals.cached_tokens,
                cache_write_tokens: totals.cache_write_tokens,
            });
        }

        let histories = self.context.histories();

        // A tool call and the result answering it are separate messages; index
        // the results so each call can be presented in its finished form.
        let outputs = histories
            .iter()
            .filter_map(|message| match message {
                Message::ToolCallResult {
                    call_id, output, ..
                } => Some((call_id.as_str(), output.as_str())),
                _ => None,
            })
            .collect::<HashMap<_, _>>();

        let mut replayed = 0_usize;

        for message in histories {
            match message {
                // Global prompts, workspace info, and results already folded
                // into the call above them were never on screen.
                Message::System(_)
                | Message::Reasoning(_)
                | Message::Compaction(_)
                | Message::ToolCallResult { .. } => continue,
                Message::Search(search) => {
                    self.view_bus
                        .broadcast(AgentViewEvent::Search(search.into()));
                }
                Message::User(prompt) => {
                    self.view_bus
                        .broadcast(AgentViewEvent::Prompt(prompt.display()));
                }
                Message::Assistant(text) => {
                    self.view_bus
                        .broadcast(AgentViewEvent::TextDelta(text.clone()));
                    // Closes the response the way the live path does, which is
                    // what draws the rule between exchanges.
                    self.view_bus.broadcast(AgentViewEvent::Completed);
                }
                Message::ToolCall {
                    call_id,
                    name,
                    arguments,
                } => {
                    let call = ToolCall::new(
                        call_id.clone(),
                        name.clone(),
                        serde_json::from_str(arguments).unwrap_or(Value::Null),
                    );

                    let presentation = match outputs.get(call_id.as_str()) {
                        Some(output) => self
                            .tool
                            .present_completed(&call, &replayed_result(call_id, output)),
                        // A call with no recorded result never came back; the
                        // session was archived or died mid-flight.
                        None => self.tool.present_running(&call),
                    };

                    self.view_bus.broadcast(AgentViewEvent::Tool(presentation));
                }
            }

            replayed += 1;
        }

        tracing::info!(
            event = "agent.view.rebroadcast",
            message_count = histories.len(),
            replayed_count = replayed,
        );
    }
}

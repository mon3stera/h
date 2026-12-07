//! The `bash` tool: blocking command execution plus background terminal
//! sessions served by a tmux or PTY backend.

mod presenter;
mod pty;
mod tmux;

#[cfg(test)]
mod tests;

use std::{
    os::unix::process::ExitStatusExt,
    process::{ExitStatus, Stdio},
};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncReadExt, net::unix::pipe, process::Command};

pub use presenter::BashPresenter;
use pty::PtyBashTool;
use tmux::TmuxBashTool;

use super::{
    ToolOutput, TypedTool,
    output::{Limits, save, save_and_preview},
    presentation::{MAX_FIELD_CHARS, truncate_chars},
};

enum BashBackend {
    Pty(PtyBashTool),
    Tmux(TmuxBashTool),
}

pub struct BashTool {
    backend: BashBackend,
}

impl BashTool {
    pub fn new() -> Self {
        Self::with_tmux_available(TmuxBashTool::available())
    }

    fn with_tmux_available(available: bool) -> Self {
        let backend = if available {
            BashBackend::Tmux(TmuxBashTool::new())
        } else {
            BashBackend::Pty(PtyBashTool::new())
        };
        let name = match &backend {
            BashBackend::Pty(_) => "pty",
            BashBackend::Tmux(_) => "tmux",
        };

        tracing::info!(event = "tool.bash.backend.selected", backend = name);
        Self { backend }
    }

    async fn call_backend(&self, args: BashToolArgs) -> anyhow::Result<BashToolOutput> {
        match &self.backend {
            BashBackend::Pty(tool) => tool.call(args).await,
            BashBackend::Tmux(tool) => tool.call(args).await,
        }
    }

    async fn cancel_backend(&self, args: BashToolArgs) -> anyhow::Result<()> {
        match &self.backend {
            BashBackend::Pty(tool) => tool.cancel(args).await,
            BashBackend::Tmux(tool) => tool.cancel(args).await,
        }
    }
}

impl Default for BashTool {
    fn default() -> Self {
        Self::new()
    }
}

async fn run_blocking(command: String, brief: bool) -> anyhow::Result<BashToolOutput> {
    if command.split_whitespace().next().is_none() {
        anyhow::bail!("Empty command");
    }

    let (status, output) = capture_output(&command).await?;
    let exit_code = status.code();
    let signal = status.signal();

    if brief && status.success() {
        let output_path = save(&output, "bash-output").await?;
        let command = truncate_chars(&command, MAX_FIELD_CHARS);

        return Ok(BashToolOutput::Succeeded {
            summary: format!("Command {command:?} succeeded."),
            exit_code: 0,
            output_path,
        });
    }

    let output = save_and_preview(&output, "bash-output", Limits::DEFAULT).await?;

    Ok(BashToolOutput::RanBlocking {
        output: output.content,
        exit_code,
        signal,
    })
}

async fn capture_output(command: &str) -> anyhow::Result<(ExitStatus, String)> {
    let (writer, mut reader) = pipe::pipe()?;
    let writer = writer.into_blocking_fd()?;
    let stderr = writer.try_clone()?;

    let mut process = Command::new("bash");
    process
        .arg("-c")
        .arg(command)
        .stdout(Stdio::from(writer))
        .stderr(Stdio::from(stderr))
        .kill_on_drop(true);

    let mut child = process.spawn()?;
    drop(process);

    let mut output = Vec::new();
    let (status, _) = tokio::try_join!(child.wait(), reader.read_to_end(&mut output))?;

    Ok((status, String::from_utf8_lossy(&output).into_owned()))
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BashToolArgs {
    /// Run a command and block until it completes.
    RunBlocking {
        /// The shell command to execute.
        command: String,
        /// Return only a short summary when the command exits successfully. Failed commands always include their output. Defaults to false.
        brief: Option<bool>,
    },
    /// Spawn a command in the background without waiting for completion.
    RunBackground {
        /// The shell command to execute.
        command: String,
        /// An existing background terminal session. A new session is created when omitted.
        session_id: Option<String>,
    },
    /// Get the log file path containing a session's historical inputs and outputs.
    LogFilePath {
        /// The background terminal session to inspect.
        session_id: String,
    },
    /// Send input or a command to a running background terminal session.
    Send {
        /// The background terminal session to receive the input.
        session_id: String,
        /// The text or command to send.
        input: String,
    },
    /// Get the buffered output generated since the last view for a running session.
    View {
        /// The background terminal session to inspect.
        session_id: String,
    },
    /// Wait until the running command in a background terminal session exits.
    Wait {
        /// The background terminal session to wait for.
        session_id: String,
    },
    /// Kill the running command in a background terminal session.
    Terminate {
        /// The background terminal session whose command should be killed.
        session_id: String,
    },
}

#[async_trait::async_trait]
impl TypedTool for BashTool {
    type Arguments = BashToolArgs;
    type Output = BashToolOutput;

    fn name(&self) -> &'static str {
        "bash"
    }

    fn description(&self) -> &'static str {
        "Execute bash commands and manage background terminal sessions; run_blocking can set brief=true to suppress successful output while preserving it in temporary files"
    }

    async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let output = match args {
            BashToolArgs::RunBlocking { command, brief } => {
                run_blocking(command, brief.unwrap_or(false)).await
            }
            args => self.call_backend(args).await,
        }?;
        let output = output.limit().await?;

        Ok(ToolOutput::new(output))
    }

    async fn cancel(&self, args: Self::Arguments) -> anyhow::Result<()> {
        if matches!(&args, BashToolArgs::RunBlocking { .. }) {
            // A blocking command is owned by its call future and configured
            // with `kill_on_drop`, so dropping that future is sufficient.
            return Ok(());
        }

        self.cancel_backend(args).await
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub enum BashToolOutput {
    FilePath {
        path: String,
    },
    Sent,
    Succeeded {
        summary: String,
        exit_code: i32,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_path: Option<String>,
    },
    RanBlocking {
        output: String,
        #[serde(default)]
        exit_code: Option<i32>,
        #[serde(default)]
        signal: Option<i32>,
    },
    Spawned {
        session_id: String,
    },
    Output {
        output: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    NoBusyCommand,
    Terminated,
    SessionBusy,
    SessionNotExist,
}

impl BashToolOutput {
    async fn limit(self) -> anyhow::Result<Self> {
        let Self::Output { output, .. } = self else {
            return Ok(self);
        };
        let preview = save_and_preview(&output, "bash-session", Limits::DEFAULT).await?;

        Ok(Self::Output {
            output: preview.content,
            path: preview.path,
        })
    }
}

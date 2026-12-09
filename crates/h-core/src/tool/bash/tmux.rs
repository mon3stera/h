//! tmux-backed background terminal sessions that preserve shell state
//! between commands.

use std::{
    env,
    ffi::OsStr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command as StdCommand, Output, Stdio},
    sync::Arc,
    time::Duration,
};

use dashmap::DashMap;
use parking_lot::Mutex;
use tokio::{
    fs::{self, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom},
    process::Command,
    sync::Mutex as AsyncMutex,
    time::{sleep, timeout},
};
use uuid::Uuid;

use super::{
    BashToolArgs, BashToolOutput, STREAM_WINDOW_LINES,
    terminal::{TerminalOutput, plain_text},
};
use crate::tool::ToolProgressReporter;

const TMUX_HISTORY_LIMIT: &str = "100000";
pub(super) const TMUX_POLL_INTERVAL: Duration = Duration::from_millis(50);
const TMUX_TERMINATE_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) struct TmuxSession {
    target: String,
    channel: String,
    worker_file: PathBuf,
    command_file: PathBuf,
    marker_file: PathBuf,
    history_file: PathBuf,
    offset: u64,
    marker: Option<String>,
    active: bool,
}

pub(super) struct TmuxBashTool {
    executable: PathBuf,
    socket: String,
    socket_path: Mutex<Option<PathBuf>>,
    sessions: DashMap<String, Arc<AsyncMutex<TmuxSession>>>,
    /// A newly allocated session is recorded before tmux starts it. If the
    /// call future is dropped, the cancellation hook can still remove it.
    pending: Mutex<Option<String>>,
}

impl TmuxBashTool {
    pub(super) fn available() -> bool {
        Self::find_executable().is_some_and(|executable| {
            StdCommand::new(executable)
                .arg("-V")
                .env_remove("TMUX")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        })
    }

    fn find_executable() -> Option<PathBuf> {
        let path = env::var_os("PATH")?;

        env::split_paths(&path).find_map(|directory| {
            let executable = directory.join("tmux");
            let metadata = executable.metadata().ok()?;

            if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
                return None;
            }

            executable.canonicalize().ok()
        })
    }

    pub(super) fn new() -> Self {
        Self::with_socket(format!(
            "h-bash-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ))
    }

    pub(super) fn with_socket(socket: String) -> Self {
        Self {
            executable: Self::find_executable().unwrap_or_else(|| PathBuf::from("tmux")),
            socket,
            socket_path: Mutex::new(None),
            sessions: DashMap::new(),
            pending: Mutex::new(None),
        }
    }

    pub(super) fn session(&self, session_id: &str) -> Option<Arc<AsyncMutex<TmuxSession>>> {
        self.sessions
            .get(session_id)
            .map(|session| Arc::clone(session.value()))
    }

    async fn tmux<I, S>(&self, args: I) -> anyhow::Result<Output>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let output = Command::new(&self.executable)
            .arg("-L")
            .arg(&self.socket)
            .args(args)
            .env_remove("TMUX")
            .output()
            .await?;

        if output.status.success() {
            return Ok(output);
        }

        let error = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("tmux command failed: {}", error.trim());
    }

    async fn has_session(&self, target: &str) -> anyhow::Result<bool> {
        let status = Command::new(&self.executable)
            .arg("-L")
            .arg(&self.socket)
            .args(["has-session", "-t", target])
            .env_remove("TMUX")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await?;

        Ok(status.success())
    }

    async fn pane_dead(&self, target: &str) -> anyhow::Result<bool> {
        let output = self
            .tmux(["display-message", "-p", "-t", target, "#{pane_dead}"])
            .await?;

        match String::from_utf8_lossy(&output.stdout).trim() {
            "0" => Ok(false),
            "1" => Ok(true),
            value => anyhow::bail!("tmux returned an invalid pane state: {value}"),
        }
    }

    pub(super) fn shell_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }

    fn path_string(path: &Path) -> anyhow::Result<&str> {
        path.to_str()
            .ok_or_else(|| anyhow::anyhow!("tmux does not support a non-UTF-8 temporary path"))
    }

    async fn write_file(path: &Path, content: &[u8]) -> anyhow::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .await?;

        file.write_all(content).await?;
        file.flush().await?;
        Ok(())
    }

    async fn create_session(&self, session: &TmuxSession) -> anyhow::Result<()> {
        let (executable, command_file, marker_file) = (
            Self::shell_quote(Self::path_string(&self.executable)?),
            Self::shell_quote(Self::path_string(&session.command_file)?),
            Self::shell_quote(Self::path_string(&session.marker_file)?),
        );
        let (socket, channel, target) = (
            Self::shell_quote(&self.socket),
            Self::shell_quote(&session.channel),
            Self::shell_quote(&session.target),
        );
        let worker = format!(
            "shopt -s expand_aliases\n\
             while {executable} -L {socket} wait-for {channel}; do\n\
                 builtin source {command_file} || true\n\
                 {executable} -L {socket} set-option -p -t {target} @h_done \"$(< {marker_file})\"\n\
             done\n"
        );
        Self::write_file(&session.worker_file, worker.as_bytes()).await?;
        Self::write_file(&session.command_file, &[]).await?;
        Self::write_file(&session.marker_file, &[]).await?;
        Self::write_file(&session.history_file, &[]).await?;

        let (cwd, worker_file) = (
            env::current_dir()?,
            Self::shell_quote(Self::path_string(&session.worker_file)?),
        );
        let bootstrap = format!("exec bash --noprofile --norc {worker_file}");
        self.tmux([
            OsStr::new("new-session"),
            OsStr::new("-d"),
            OsStr::new("-s"),
            OsStr::new(&session.target),
            OsStr::new("-c"),
            cwd.as_os_str(),
            OsStr::new(&bootstrap),
        ])
        .await?;

        let socket_path = self
            .tmux(["display-message", "-p", "#{socket_path}"])
            .await?;
        let socket_path = String::from_utf8_lossy(&socket_path.stdout)
            .trim()
            .to_owned();
        *self.socket_path.lock() = Some(PathBuf::from(socket_path));

        let history_file = Self::shell_quote(Self::path_string(&session.history_file)?);
        let pipe = format!("cat >> {history_file}");
        let setup = async {
            self.tmux([
                "set-option",
                "-w",
                "-t",
                &session.target,
                "remain-on-exit",
                "on",
            ])
            .await?;
            self.tmux([
                "set-option",
                "-w",
                "-t",
                &session.target,
                "history-limit",
                TMUX_HISTORY_LIMIT,
            ])
            .await?;
            self.tmux(["pipe-pane", "-t", &session.target, &pipe])
                .await?;

            Ok::<_, anyhow::Error>(())
        }
        .await;

        if let Err(error) = setup {
            let _ = self.tmux(["kill-session", "-t", &session.target]).await;
            return Err(error);
        }

        Ok(())
    }

    async fn start(&self, session: &mut TmuxSession, command: &str) -> anyhow::Result<()> {
        let marker = Uuid::new_v4().simple().to_string();
        Self::write_file(&session.command_file, command.as_bytes()).await?;
        Self::write_file(&session.marker_file, marker.as_bytes()).await?;

        let history_len = fs::metadata(&session.history_file).await?.len();
        self.tmux(["set-option", "-p", "-t", &session.target, "@h_done", ""])
            .await?;

        session.offset = history_len;
        session.marker = Some(marker);
        session.active = true;

        if let Err(error) = self.tmux(["wait-for", "-S", &session.channel]).await {
            session.marker = None;
            session.active = false;
            return Err(error);
        }

        Ok(())
    }

    pub(super) async fn command_done(&self, session: &TmuxSession) -> anyhow::Result<bool> {
        let Some(marker) = &session.marker else {
            return Ok(!session.active);
        };

        if !self.has_session(&session.target).await? || self.pane_dead(&session.target).await? {
            return Ok(true);
        }

        let output = self
            .tmux(["show-options", "-p", "-v", "-t", &session.target, "@h_done"])
            .await?;

        Ok(String::from_utf8_lossy(&output.stdout).trim() == marker)
    }

    async fn wait_for_completion(&self, session: &TmuxSession) -> anyhow::Result<()> {
        while !self.command_done(session).await? {
            sleep(TMUX_POLL_INTERVAL).await;
        }

        // Completion is signalled from the pane after the command returns.
        // Give pipe-pane one scheduling interval to flush the preceding bytes.
        sleep(TMUX_POLL_INTERVAL).await;
        Ok(())
    }

    async fn read_new(session: &mut TmuxSession) -> anyhow::Result<Vec<u8>> {
        let mut file = OpenOptions::new()
            .read(true)
            .open(&session.history_file)
            .await?;

        file.seek(SeekFrom::Start(session.offset)).await?;

        let mut content = Vec::new();
        file.read_to_end(&mut content).await?;
        session.offset = session.offset.saturating_add(content.len() as u64);

        Ok(content)
    }

    pub(super) async fn run_background(
        &self,
        session_id: Option<String>,
        command: String,
    ) -> anyhow::Result<BashToolOutput> {
        if let Some(session_id) = session_id {
            let Some(session) = self.session(&session_id) else {
                return Ok(BashToolOutput::SessionNotExist);
            };
            let mut session = session.lock().await;

            if !self.has_session(&session.target).await? || self.pane_dead(&session.target).await? {
                return Ok(BashToolOutput::SessionNotExist);
            }

            if session.active {
                if !self.command_done(&session).await? {
                    return Ok(BashToolOutput::SessionBusy);
                }

                self.wait_for_completion(&session).await?;
                session.active = false;
                session.marker = None;
            }

            if self.pane_dead(&session.target).await? {
                return Ok(BashToolOutput::SessionNotExist);
            }

            self.start(&mut session, &command).await?;
            return Ok(BashToolOutput::Spawned { session_id });
        }

        let session_id = Uuid::new_v4().to_string();
        let file_prefix = env::temp_dir().join(format!("h_tmux_{session_id}"));
        let session = Arc::new(AsyncMutex::new(TmuxSession {
            target: format!("h-{session_id}"),
            channel: format!("h-command-{session_id}"),
            worker_file: file_prefix.with_extension("worker.sh"),
            command_file: file_prefix.with_extension("command.sh"),
            marker_file: file_prefix.with_extension("marker"),
            history_file: file_prefix.with_extension("log"),
            offset: 0,
            marker: None,
            active: false,
        }));

        self.sessions
            .insert(session_id.clone(), Arc::clone(&session));
        *self.pending.lock() = Some(session_id.clone());

        let result = {
            let mut session = session.lock().await;

            match self.create_session(&session).await {
                Ok(()) => self.start(&mut session, &command).await,
                Err(error) => Err(error),
            }
        };

        {
            let mut pending = self.pending.lock();
            if pending.as_deref() == Some(&session_id) {
                pending.take();
            }
        }

        if let Err(error) = result {
            let session = session.lock().await;
            if self.has_session(&session.target).await.unwrap_or(false) {
                let _ = self.tmux(["kill-session", "-t", &session.target]).await;
            }
            Self::cleanup_files(&session).await;
            drop(session);

            self.sessions.remove(&session_id);
            return Err(error);
        }

        Ok(BashToolOutput::Spawned { session_id })
    }

    pub(super) async fn view(&self, session_id: String) -> anyhow::Result<BashToolOutput> {
        let Some(session) = self.session(&session_id) else {
            return Ok(BashToolOutput::SessionNotExist);
        };
        let mut session = session.lock().await;

        if !session.active {
            return Ok(BashToolOutput::NoBusyCommand);
        }

        let output = plain_text(&Self::read_new(&mut session).await?);
        Ok(BashToolOutput::Output { output, path: None })
    }

    pub(super) async fn wait(
        &self,
        session_id: String,
        progress: &ToolProgressReporter,
    ) -> anyhow::Result<BashToolOutput> {
        let Some(session) = self.session(&session_id) else {
            return Ok(BashToolOutput::SessionNotExist);
        };
        let mut session = session.lock().await;

        if !session.active {
            return Ok(BashToolOutput::NoBusyCommand);
        }

        // Preserve the original bytes until the preview has applied cursor
        // movement and line erases. The pane log remains an unmodified stream.
        let mut output = TerminalOutput::new(usize::MAX);

        while !self.command_done(&session).await? {
            let chunk = Self::read_new(&mut session).await?;
            if !chunk.is_empty() {
                output.push_bytes(&chunk);
                if let Some(snapshot) = output.snapshot(STREAM_WINDOW_LINES) {
                    progress.report(snapshot);
                }
            }
            sleep(TMUX_POLL_INTERVAL).await;
        }

        // Completion is signalled from the pane after the command returns.
        // Give pipe-pane one scheduling interval to flush the preceding bytes.
        sleep(TMUX_POLL_INTERVAL).await;

        let tail = Self::read_new(&mut session).await?;
        if !tail.is_empty() {
            output.push_bytes(&tail);
            if let Some(snapshot) = output.snapshot(STREAM_WINDOW_LINES) {
                progress.report(snapshot);
            }
        }

        session.active = false;
        session.marker = None;
        Ok(BashToolOutput::Output {
            output: output.into_text(),
            path: None,
        })
    }

    pub(super) async fn terminate(&self, session_id: String) -> anyhow::Result<BashToolOutput> {
        let Some(session) = self.session(&session_id) else {
            return Ok(BashToolOutput::SessionNotExist);
        };
        let mut session = session.lock().await;

        if !session.active || self.command_done(&session).await? {
            session.active = false;
            session.marker = None;
            return Ok(BashToolOutput::NoBusyCommand);
        }

        self.tmux(["send-keys", "-t", &session.target, "C-c"])
            .await?;

        let completed = timeout(TMUX_TERMINATE_TIMEOUT, self.wait_for_completion(&session)).await;
        if completed.is_err() {
            self.tmux(["kill-session", "-t", &session.target]).await?;
        } else {
            completed??;
        }

        session.active = false;
        session.marker = None;
        Ok(BashToolOutput::Terminated)
    }

    pub(super) async fn log_path(&self, session_id: String) -> BashToolOutput {
        let Some(session) = self.session(&session_id) else {
            return BashToolOutput::SessionNotExist;
        };
        let session = session.lock().await;

        BashToolOutput::FilePath {
            path: session.history_file.display().to_string(),
        }
    }

    pub(super) async fn send(
        &self,
        session_id: String,
        input: String,
    ) -> anyhow::Result<BashToolOutput> {
        let Some(session) = self.session(&session_id) else {
            return Ok(BashToolOutput::SessionNotExist);
        };
        let session = session.lock().await;

        if !session.active || self.command_done(&session).await? {
            return Ok(BashToolOutput::NoBusyCommand);
        }

        let buffer = format!("h-input-{}", Uuid::new_v4().simple());
        let mut process = Command::new(&self.executable)
            .arg("-L")
            .arg(&self.socket)
            .args(["load-buffer", "-b", &buffer, "-"])
            .env_remove("TMUX")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stdin = process
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("tmux input pipe was not created"))?;

        stdin.write_all(input.as_bytes()).await?;
        drop(stdin);

        let output = process.wait_with_output().await?;
        if !output.status.success() {
            let error = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("tmux command failed: {}", error.trim());
        }

        self.tmux(["paste-buffer", "-d", "-b", &buffer, "-t", &session.target])
            .await?;
        Ok(BashToolOutput::Sent)
    }

    async fn cleanup_files(session: &TmuxSession) {
        for path in [
            &session.worker_file,
            &session.command_file,
            &session.marker_file,
            &session.history_file,
        ] {
            let _ = fs::remove_file(path).await;
        }
    }

    pub(super) async fn call(
        &self,
        args: BashToolArgs,
        progress: &ToolProgressReporter,
    ) -> anyhow::Result<BashToolOutput> {
        match args {
            BashToolArgs::RunBackground {
                command,
                session_id,
            } => self.run_background(session_id, command).await,
            BashToolArgs::LogFilePath { session_id } => Ok(self.log_path(session_id).await),
            BashToolArgs::Send { session_id, input } => self.send(session_id, input).await,
            BashToolArgs::View { session_id } => self.view(session_id).await,
            BashToolArgs::Wait { session_id } => self.wait(session_id, progress).await,
            BashToolArgs::Terminate { session_id } => self.terminate(session_id).await,
            BashToolArgs::RunBlocking { .. } => unreachable!("blocking calls bypass the backend"),
        }
    }

    pub(super) async fn cancel(&self, args: BashToolArgs) -> anyhow::Result<()> {
        let (session_id, was_pending) = match args {
            BashToolArgs::RunBackground {
                session_id: Some(session_id),
                ..
            }
            | BashToolArgs::Wait { session_id } => (Some(session_id), false),
            BashToolArgs::RunBackground {
                session_id: None, ..
            } => (self.pending.lock().take(), true),
            _ => (None, false),
        };

        if let Some(session_id) = session_id {
            if was_pending && let Some((_, session)) = self.sessions.remove(&session_id) {
                let session = session.lock().await;
                if self.has_session(&session.target).await? {
                    let _ = self.tmux(["kill-session", "-t", &session.target]).await;
                }
                Self::cleanup_files(&session).await;
            } else {
                let _ = self.terminate(session_id).await?;
            }
        }

        Ok(())
    }
}

impl Drop for TmuxBashTool {
    fn drop(&mut self) {
        let _ = StdCommand::new(&self.executable)
            .arg("-L")
            .arg(&self.socket)
            .arg("kill-server")
            .env_remove("TMUX")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        if let Some(socket_path) = self.socket_path.get_mut().take() {
            let _ = std::fs::remove_file(socket_path);
        }

        for session in &self.sessions {
            if let Ok(session) = session.value().try_lock() {
                for path in [
                    &session.worker_file,
                    &session.command_file,
                    &session.marker_file,
                    &session.history_file,
                ] {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
}

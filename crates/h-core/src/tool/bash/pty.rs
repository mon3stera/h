//! PTY-backed background terminal sessions driven through `expectrl`.

use std::{
    io::{self, Write},
    path::PathBuf,
    sync::Arc,
};

use dashmap::{
    DashMap,
    mapref::one::{Ref, RefMut},
};
use expectrl::{
    AsyncExpect, Session,
    process::unix::{AsyncPtyStream, UnixProcess},
    repl::ReplSession,
    stream::log::{self, LogStream},
};
use parking_lot::Mutex;
use tokio::{fs::OpenOptions, io::AsyncWriteExt};
use uuid::Uuid;

use super::{BashToolArgs, BashToolOutput};

#[derive(Debug, Clone)]
struct MemoryLog {
    history_file: PathBuf,
    inner: Arc<Mutex<String>>,
}

impl MemoryLog {
    fn new() -> Self {
        Self {
            history_file: PathBuf::from(format!("/tmp/h_{}", Uuid::new_v4())),
            inner: Arc::new(Mutex::new(String::new())),
        }
    }
}

impl Write for MemoryLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut inner = self.inner.lock();
        let cleaned = strip_ansi_escapes::strip(buf);

        inner.push_str(&String::from_utf8_lossy(&cleaned));
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct BashSession {
    id: String,
    session: ReplSession<Session<UnixProcess, LogStream<AsyncPtyStream, MemoryLog>>>,
    memory: MemoryLog,
    is_busy: bool,
}

enum SpawnResult {
    Ok,
    Busy,
}

enum KillResult {
    Ok,
    NoBusyCommand,
}

enum WaitResult {
    Ok { output: String },
    NoBusyCommand,
}

enum ViewResult {
    Ok { output: String },
    NoBusyCommand,
}

impl BashSession {
    async fn kill(&mut self) -> anyhow::Result<KillResult> {
        if !self.is_busy {
            return Ok(KillResult::NoBusyCommand);
        }

        self.session.send(&[3]).await?;
        Ok(KillResult::Ok)
    }

    async fn archive_log(&mut self) -> anyhow::Result<String> {
        let content = self.memory.inner.lock().clone();
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .append(true)
            .open(&self.memory.history_file)
            .await?;
        let content = strip_ansi_escapes::strip(content);

        file.write_all(&content).await?;
        self.memory.inner.lock().clear();
        Ok(String::from_utf8_lossy(&content).into_owned())
    }

    async fn view(&mut self) -> anyhow::Result<ViewResult> {
        if !self.is_busy {
            return Ok(ViewResult::NoBusyCommand);
        }

        let output = self.archive_log().await?;

        Ok(ViewResult::Ok { output })
    }

    async fn send(&mut self, buf: &[u8]) -> anyhow::Result<()> {
        self.session.send(buf).await?;
        Ok(())
    }

    fn log_file(&self) -> String {
        self.memory.history_file.display().to_string()
    }

    async fn wait(&mut self) -> anyhow::Result<WaitResult> {
        if !self.is_busy {
            return Ok(WaitResult::NoBusyCommand);
        }

        self.session.expect_prompt().await?;
        self.is_busy = false;

        let output = self.archive_log().await?;

        Ok(WaitResult::Ok { output })
    }

    async fn spawn(&mut self, command: impl AsRef<str>) -> anyhow::Result<SpawnResult> {
        let command = command.as_ref();

        if self.is_busy {
            return Ok(SpawnResult::Busy);
        }

        self.is_busy = true;
        self.session.send_line(command).await?;
        Ok(SpawnResult::Ok)
    }
}

pub(super) struct PtyBashTool {
    sessions: DashMap<String, BashSession>,
}

impl PtyBashTool {
    pub(super) fn new() -> Self {
        Self {
            sessions: DashMap::new(),
        }
    }

    async fn spawn(&self) -> anyhow::Result<String> {
        const DEFAULT_PROMPT: &str = "EXPECT_PROMPT";

        let (session_id, memory_log) = (Uuid::new_v4().to_string(), MemoryLog::new());
        let mut command = std::process::Command::new("bash");

        command.env("PS1", DEFAULT_PROMPT);
        command.env(
            "PROMPT_COMMAND",
            "PS1=EXPECT_PROMPT; unset PROMPT_COMMAND; bind 'set enable-bracketed-paste off'",
        );

        let session = expectrl::session::Session::spawn(command)?;
        let session = expectrl::session::log(session, memory_log.clone())?;
        let mut bash: ReplSession<
            Session<
                UnixProcess,
                log::LogStream<expectrl::process::unix::AsyncPtyStream, MemoryLog>,
            >,
        > = ReplSession::new(session, DEFAULT_PROMPT);

        bash.set_quit_command("quit");
        bash.expect_prompt().await?;

        self.sessions.insert(
            session_id.clone(),
            BashSession {
                id: session_id.clone(),
                session: bash,
                memory: memory_log,
                is_busy: false,
            },
        );

        Ok(session_id)
    }

    async fn get_mut(
        &self,
        session_id: impl AsRef<str>,
    ) -> Option<RefMut<'_, String, BashSession>> {
        self.sessions.get_mut(session_id.as_ref())
    }

    async fn get(&self, session_id: impl AsRef<str>) -> Option<Ref<'_, String, BashSession>> {
        self.sessions.get(session_id.as_ref())
    }

    async fn get_or_spawn(
        &self,
        session_id: Option<String>,
    ) -> anyhow::Result<RefMut<'_, String, BashSession>> {
        if let Some(session_id) = session_id {
            return Ok(self.sessions.get_mut(&session_id).unwrap());
        }

        let session_id = self.spawn().await?;
        Ok(self.sessions.get_mut(&session_id).unwrap())
    }

    async fn run_background(
        &self,
        session_id: Option<String>,
        command: String,
    ) -> anyhow::Result<BashToolOutput> {
        if let Some(session_id) = &session_id
            && !self.sessions.contains_key(session_id)
        {
            return Ok(BashToolOutput::SessionNotExist);
        }

        let mut session = self.get_or_spawn(session_id).await?;

        match session.spawn(command).await? {
            SpawnResult::Ok => {}
            SpawnResult::Busy => return Ok(BashToolOutput::SessionBusy),
        }

        Ok(BashToolOutput::Spawned {
            session_id: session.id.clone(),
        })
    }

    async fn view(&self, session_id: String) -> anyhow::Result<BashToolOutput> {
        let mut session = match self.get_mut(&session_id).await {
            Some(session) => session,
            None => return Ok(BashToolOutput::SessionNotExist),
        };
        match session.view().await? {
            ViewResult::NoBusyCommand => Ok(BashToolOutput::NoBusyCommand),
            ViewResult::Ok { output } => Ok(BashToolOutput::Output { output, path: None }),
        }
    }

    async fn wait(&self, session_id: String) -> anyhow::Result<BashToolOutput> {
        let mut session = match self.get_mut(&session_id).await {
            Some(session) => session,
            None => return Ok(BashToolOutput::SessionNotExist),
        };
        match session.wait().await? {
            WaitResult::NoBusyCommand => Ok(BashToolOutput::NoBusyCommand),
            WaitResult::Ok { output } => Ok(BashToolOutput::Output { output, path: None }),
        }
    }

    async fn terminate(&self, session_id: String) -> anyhow::Result<BashToolOutput> {
        let mut session = match self.get_mut(&session_id).await {
            Some(session) => session,
            None => return Ok(BashToolOutput::SessionNotExist),
        };

        match session.kill().await? {
            KillResult::Ok => Ok(BashToolOutput::Terminated),
            KillResult::NoBusyCommand => Ok(BashToolOutput::NoBusyCommand),
        }
    }

    async fn log_path(&self, session_id: String) -> BashToolOutput {
        let session = match self.get(&session_id).await {
            Some(session) => session,
            None => return BashToolOutput::SessionNotExist,
        };

        BashToolOutput::FilePath {
            path: session.log_file(),
        }
    }

    async fn send(
        &self,
        session_id: String,
        input: impl AsRef<[u8]>,
    ) -> anyhow::Result<BashToolOutput> {
        let input = input.as_ref();
        let mut session = match self.get_mut(&session_id).await {
            Some(session) => session,
            None => return Ok(BashToolOutput::SessionNotExist),
        };

        session.send(input).await?;
        Ok(BashToolOutput::Sent)
    }

    pub(super) async fn call(&self, args: BashToolArgs) -> anyhow::Result<BashToolOutput> {
        match args {
            BashToolArgs::RunBackground {
                command,
                session_id,
            } => self.run_background(session_id, command).await,
            BashToolArgs::LogFilePath { session_id } => Ok(self.log_path(session_id).await),
            BashToolArgs::Send { session_id, input } => self.send(session_id, input).await,
            BashToolArgs::View { session_id } => self.view(session_id).await,
            BashToolArgs::Wait { session_id } => self.wait(session_id).await,
            BashToolArgs::Terminate { session_id } => self.terminate(session_id).await,
            BashToolArgs::RunBlocking { .. } => unreachable!("blocking calls bypass the backend"),
        }
    }

    pub(super) async fn cancel(&self, args: BashToolArgs) -> anyhow::Result<()> {
        let session_id = match args {
            BashToolArgs::RunBackground {
                session_id: Some(session_id),
                ..
            }
            | BashToolArgs::Wait { session_id } => Some(session_id),
            _ => None,
        };

        if let Some(session_id) = session_id {
            let _ = self.terminate(session_id).await?;
        }

        Ok(())
    }
}

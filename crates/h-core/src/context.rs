//! The conversation context: the canonical history of one session, its
//! provider-facing projection, and the prompts injected at startup.

mod archive;
mod message;
mod workspace;

#[cfg(test)]
mod tests;

use std::{
    io,
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use shellexpand::tilde;
use tokio::{fs::File, io::AsyncReadExt};
use uuid::Uuid;

pub(crate) use self::workspace::built_in_workspace_info;
use self::workspace::{CommandAvailability, harness_prompt};
pub use self::{
    archive::{SessionMeta, archive_dir, list_sessions},
    message::{Message, Search, SearchAction, SearchSource, SearchStatus, SearchView},
    workspace::{Git, Today, WorkDir, WorkspaceInfo},
};
use crate::{
    event::Usage,
    model::{Compaction, Identity},
    tool::ToolRegistry,
};

pub const DEFAULT_TOOL_SUMMARY_TURN_INTERVAL: usize = 8;

/// Session-wide token accounting, summed over every request whose usage the
/// provider reported. Feeds the cache hit rate and spend the UI shows, and is
/// archived with the session so a resume keeps the running totals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTotals {
    pub input_tokens: usize,
    pub output_tokens: usize,
    pub cached_tokens: usize,
    pub cache_write_tokens: usize,
}

impl SessionTotals {
    /// Folds one reported request's usage into the running totals.
    pub fn add(&mut self, usage: Usage) {
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
        self.cached_tokens = self
            .cached_tokens
            .saturating_add(usage.cached_tokens.unwrap_or(0));
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(usage.cache_write_tokens.unwrap_or(0));
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Context {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    forked_from: Option<String>,
    buf: String,
    histories: Vec<Message>,
    /// The latest tokenized size of the provider-facing history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_count: Option<usize>,
    #[serde(default)]
    tool_compaction: ToolCompaction,
    /// Session-wide provider-reported token totals, archived with the session
    /// so a resume keeps the cache statistic and spend visible.
    #[serde(default)]
    session_totals: SessionTotals,
    /// The upstream this conversation belongs to, recorded so a resumed
    /// session can be matched to the profile that archived it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<Identity>,
}

#[derive(Default, Serialize, Deserialize, Clone)]
struct ToolCompaction {
    #[serde(default)]
    frozen_outputs: Vec<FrozenOutput>,
    compacted_until: usize,
    completed_turns: usize,
}

#[derive(Serialize, Deserialize, Clone)]
struct FrozenOutput {
    index: usize,
    content: String,
}

impl Context {
    pub fn inject_system_prompt(&mut self, prompt: String) -> &mut Self {
        debug_assert!(!prompt.trim().is_empty());
        self.histories_mut().push(Message::System(prompt));
        self
    }

    pub fn inject_harness_prompt(&mut self, executable: &Path) -> &mut Self {
        self.inject_system_prompt(render_harness_prompt(executable))
    }

    pub async fn inject_global_prompts(&mut self) -> anyhow::Result<&mut Self> {
        if let Some(prompt) = load_global_prompts().await? {
            self.histories_mut().push(Message::System(prompt));
        }
        Ok(self)
    }

    pub fn inject_skill_catalog(&mut self, catalog: String) -> &mut Self {
        self.inject_system_prompt(catalog)
    }

    pub async fn inject_workspace_info(
        &mut self,
        info: impl AsRef<[Box<dyn WorkspaceInfo>]>,
    ) -> anyhow::Result<&mut Self> {
        let prompt = render_workspace_info(info).await;
        self.histories_mut().push(Message::System(prompt));
        Ok(self)
    }
}

impl Default for Context {
    fn default() -> Self {
        Self::new()
    }
}

impl Context {
    pub fn new() -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            forked_from: None,
            buf: String::new(),
            histories: Vec::new(),
            token_count: None,
            tool_compaction: ToolCompaction::default(),
            session_totals: SessionTotals::default(),
            identity: None,
        }
    }

    pub fn id(&self) -> String {
        self.id.clone()
    }

    pub fn prepare_buf(&mut self) {
        self.buf = String::new();
    }

    pub fn append_buf(&mut self, n: impl AsRef<str>) {
        self.buf.push_str(n.as_ref());
    }

    /// Closes the streaming buffer into a message, unless nothing was streamed.
    ///
    /// This is called at every boundary of a turn — before a tool call, after its
    /// result, and on completion — and most of those boundaries have no text
    /// waiting. Recording those as empty assistant turns would send the provider
    /// a history of blank replies, which reads as the model having finished with
    /// nothing to say.
    pub fn finalize_buf(&mut self, f: impl FnOnce(String) -> Message) {
        let buf = std::mem::take(&mut self.buf);

        if buf.trim().is_empty() {
            return;
        }

        self.histories.push(f(buf));
    }

    pub fn histories(&self) -> &[Message] {
        &self.histories
    }

    /// Unflushed assistant text buffered during the current stream.
    pub fn buf(&self) -> &str {
        &self.buf
    }

    pub fn token_count(&self) -> Option<usize> {
        self.token_count
    }

    pub fn set_token_count(&mut self, count: Option<usize>) {
        self.token_count = count;
    }

    /// Session-wide provider-reported token totals; zero until the first
    /// request settles with usage.
    pub fn session_totals(&self) -> SessionTotals {
        self.session_totals
    }

    /// Folds one reported request into the session totals.
    pub fn add_session_usage(&mut self, usage: Usage) {
        self.session_totals.add(usage);
    }

    /// Provider-facing projection. Frozen tool results retain their call
    /// structure but use compact outputs, and the latest provider compaction
    /// replaces everything before it except the leading system prefix.
    pub fn provider_messages(&self) -> Vec<Message> {
        let mut messages = self.histories.clone();

        for frozen in &self.tool_compaction.frozen_outputs {
            let Some(Message::ToolCallResult { output, images, .. }) =
                messages.get_mut(frozen.index)
            else {
                debug_assert!(false, "frozen output must reference a tool result");
                continue;
            };

            output.clone_from(&frozen.content);
            images.clear();
        }

        let Some(boundary) = messages
            .iter()
            .rposition(|message| matches!(message, Message::Compaction(_)))
        else {
            return messages;
        };
        let system_end = messages
            .iter()
            .take_while(|message| matches!(message, Message::System(_)))
            .count();
        let mut projected = Vec::with_capacity(system_end + messages.len() - boundary);

        projected.extend(messages[..system_end].iter().cloned());
        projected.extend(messages[boundary..].iter().cloned());
        projected
    }

    /// Includes the assistant text currently arriving from the provider so
    /// token estimates can advance before the response reaches a boundary.
    pub fn provider_messages_with_buf(&self) -> Vec<Message> {
        let mut messages = self.provider_messages();

        if !self.buf.trim().is_empty() {
            messages.push(Message::Assistant(self.buf.clone()));
        }

        messages
    }

    /// Builds the standalone compact request without the leading system
    /// prefix. Normal provider requests add that prefix back afterwards.
    pub fn compaction_input(&self) -> Vec<Message> {
        let messages = self.provider_messages();
        let system_end = messages
            .iter()
            .take_while(|message| matches!(message, Message::System(_)))
            .count();

        messages[system_end..].to_vec()
    }

    /// Records the provider's compacted window as the new projection boundary
    /// while retaining canonical histories for replay and archival.
    pub fn apply_compaction(&mut self, compaction: Compaction) {
        self.histories.push(Message::Compaction(compaction));
        self.token_count = None;
        self.tool_compaction = ToolCompaction {
            compacted_until: self.histories.len(),
            ..ToolCompaction::default()
        };
    }

    /// Records one completed Agent turn and periodically freezes old tool outputs.
    pub fn complete_turn(&mut self, interval: NonZeroUsize, tools: &ToolRegistry) {
        self.tool_compaction.completed_turns =
            self.tool_compaction.completed_turns.saturating_add(1);

        if self.tool_compaction.completed_turns < interval.get() {
            return;
        }

        self.tool_compaction.completed_turns = 0;
        self.freeze_tool_outputs(tools);
    }

    /// Immediately freezes every successful tool output that can be compacted.
    pub fn compact_tool_outputs(&mut self, tools: &ToolRegistry) -> bool {
        self.tool_compaction.completed_turns = 0;
        self.freeze_tool_outputs(tools)
    }

    fn freeze_tool_outputs(&mut self, tools: &ToolRegistry) -> bool {
        let start = self
            .tool_compaction
            .compacted_until
            .min(self.histories.len());
        let frozen_before = self.tool_compaction.frozen_outputs.len();
        let mut index = start;

        while index < self.histories.len() {
            let pair = match (&self.histories[index], self.histories.get(index + 1)) {
                (
                    Message::ToolCall { call_id, name, .. },
                    Some(Message::ToolCallResult {
                        call_id: result_id,
                        summary: Some(summary),
                        ..
                    }),
                ) if call_id == result_id => Some((name.as_str(), summary)),
                _ => None,
            };

            let Some((name, summary)) = pair else {
                index += 1;
                continue;
            };

            match tools.compact(name, summary) {
                Ok(Some(content)) => self.tool_compaction.frozen_outputs.push(FrozenOutput {
                    index: index + 1,
                    content,
                }),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        event = "context.tool_output.compaction_rejected",
                        tool_name = name,
                        history_index = index,
                        error = error.to_string(),
                    );
                }
            }

            index += 2;
        }

        self.tool_compaction.compacted_until = self.histories.len();

        tracing::info!(
            event = "context.tool_output.compacted",
            scan_start = start,
            scan_end = self.tool_compaction.compacted_until,
            frozen_output_count = self.tool_compaction.frozen_outputs.len(),
        );

        self.tool_compaction.frozen_outputs.len() > frozen_before
    }

    /// The prompts the user sent, oldest first.
    pub fn prompts(&self) -> Vec<String> {
        self.histories
            .iter()
            .filter_map(|message| match message {
                Message::User(prompt) => {
                    let text = prompt.text();

                    (!text.trim().is_empty()).then_some(text)
                }
                _ => None,
            })
            .collect()
    }

    /// Whether anything happened worth keeping. System messages are injected on
    /// every start, so a context holding only those is an untouched session.
    pub fn has_exchange(&self) -> bool {
        self.histories
            .iter()
            .any(|message| !matches!(message, Message::System(_)))
    }

    /// Copies the conversation into a new session. This only takes the core
    /// snapshot: the caller handles persistence and any projector state.
    /// Usage belongs to the session that incurred it, not to its descendants.
    pub(crate) fn fork(&self) -> Self {
        debug_assert!(self.buf.is_empty(), "fork at a settled turn boundary");
        Self {
            id: Uuid::new_v4().to_string(),
            forked_from: Some(self.id()),
            session_totals: SessionTotals::default(),
            ..self.clone()
        }
    }

    /// Keeps the session instructions while dropping the old conversation and
    /// assigning a new archive identity. The upstream identity survives: a
    /// fresh session still belongs to the same provider.
    pub fn start_session(&mut self) {
        let system = self
            .histories
            .iter()
            .filter(|message| matches!(message, Message::System(_)))
            .cloned()
            .collect();
        let identity = self.identity.clone();

        *self = Self {
            histories: system,
            identity,
            ..Self::new()
        };
    }

    pub fn histories_mut(&mut self) -> &mut Vec<Message> {
        &mut self.histories
    }

    /// The upstream this conversation is bound to, when one was recorded.
    pub(crate) fn identity(&self) -> Option<&Identity> {
        self.identity.as_ref()
    }

    pub(crate) fn set_identity(&mut self, identity: Option<Identity>) {
        self.identity = identity;
    }
}

pub(crate) fn render_harness_prompt(executable: &Path) -> String {
    harness_prompt(executable, CommandAvailability::detect())
}

pub(crate) async fn load_global_prompts() -> anyhow::Result<Option<String>> {
    let mut prompts = Vec::new();
    let mut total_bytes = 0_usize;

    for f in extra_prompt_paths() {
        let mut file = match File::open(f).await {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(anyhow::Error::from(e)),
        };

        let mut content = String::new();

        file.read_to_string(&mut content).await?;
        total_bytes += content.len();

        prompts.push(content);
    }

    tracing::info!(
        event = "context.global_prompts.loaded",
        prompt_source_count = prompts.len(),
        total_bytes
    );

    let joined = prompts.join("\n");
    if joined.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(joined))
    }
}

pub(crate) async fn render_workspace_info(info: impl AsRef<[Box<dyn WorkspaceInfo>]>) -> String {
    let info = info.as_ref();
    let mut prompts = Vec::new();

    for i in info {
        match i.prompt().await {
            Ok(prompt) => prompts.push(prompt),
            Err(e) => prompts.push(format!("{}: {e}", i.info_category())),
        }
    }

    let prompt = prompts.join("\n\n");

    tracing::info!(
        event = "context.workspace_info.loaded",
        prompt_source_count = prompts.len(),
        total_bytes = prompt.len()
    );

    prompt
}

fn extra_prompt_paths() -> Vec<PathBuf> {
    vec![".h/AGENTS.md", "~/.claude/CLAUDE.md", "~/.h/AGENTS.md"]
        .into_iter()
        .map(|s| PathBuf::from(tilde(s).as_ref()))
        .collect()
}

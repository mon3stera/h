//! Stateful background Actor manager for depth-1 subagents.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use chorda::Ctx;
use h_core::{
    agent::Agent,
    config::ReasoningEffort,
    event::{AgentCommand, AgentViewEvent, SubagentRunState, SubagentView},
    input::UserInput,
    loop_plugin::{LoopCommandSender, ViewEvents},
    model::{LlmService, Model},
    tool::ToolCatalog,
};
use parking_lot::Mutex;
use serde::Serialize;
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

/// Tools that may never be delegated to a child agent:
/// - `ask`: would contend for terminal user input focus
/// - `subagent_*`: enforces strict `depth = 1` (no recursive spawning)
/// - `tool_expand`: child agents receive their exact allowlist directly
pub const NON_DELEGATABLE_TOOLS: &[&str] = &["ask", "subagent_*", "tool_expand"];

pub const DEFAULT_SUBAGENT_TOOLS: &[&str] = &["read_file", "grep"];
const MAX_RECENT_ACTIVITY: usize = 6;
const MAX_TRANSCRIPT_EVENTS: usize = 512;
const MAX_DETAIL_CHARS: usize = 72;
const MAX_OUTPUT_SNIPPET_CHARS: usize = 12_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitMode {
    Any,
    All,
}

#[derive(Clone, Debug, Serialize)]
pub struct SubagentSnapshot {
    pub id: String,
    pub name: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_effort: Option<String>,
    pub tools: Vec<String>,
    pub state: SubagentRunState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub steps: usize,
    pub total_tokens: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recent_activity: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Why the last turn ended when that is not simply "the agent finished":
    /// `"completed"`, `"max_requests"`, or `"cancelled"`. Omitted for a plain
    /// error, whose `last_error` already carries the cause.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_reason: Option<&'static str>,
}

#[derive(Clone, Debug, Serialize)]
pub struct WaitOutcome {
    pub reason: &'static str,
    pub timed_out: bool,
    pub has_error: bool,
    pub agents: Vec<SubagentSnapshot>,
}

pub struct SpawnSpec {
    pub name: String,
    pub prompt: String,
    pub tools: Option<Vec<String>>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub max_requests: Option<usize>,
}

enum ActorCmd {
    RunPrompt(UserInput),
}

/// An in-memory transcript and the updates strictly after that snapshot.
pub struct SubagentTranscript {
    pub history: Vec<AgentViewEvent>,
    pub updates: mpsc::UnboundedReceiver<AgentViewEvent>,
}

#[derive(Default)]
struct TranscriptLog {
    history: VecDeque<AgentViewEvent>,
    subscribers: Vec<mpsc::UnboundedSender<AgentViewEvent>>,
    truncated: bool,
}

impl TranscriptLog {
    fn push(&mut self, event: AgentViewEvent) {
        self.subscribers
            .retain(|subscriber| !subscriber.is_closed() && subscriber.send(event.clone()).is_ok());
        // Keep useful replay events rather than a copy of each streamed token
        // or every progress redraw. Live observers still receive all updates.
        match (&event, self.history.back_mut()) {
            (AgentViewEvent::TextDelta(delta), Some(AgentViewEvent::TextDelta(text))) => {
                text.push_str(delta);
                return;
            }
            (AgentViewEvent::Tool(next), Some(AgentViewEvent::Tool(last)))
                if next.call_id == last.call_id =>
            {
                *last = next.clone();
                return;
            }
            _ => {}
        }
        if self.history.len() == MAX_TRANSCRIPT_EVENTS {
            self.history.pop_front();
            self.truncated = true;
        }
        self.history.push_back(event);
    }

    fn subscribe(&mut self) -> SubagentTranscript {
        let mut history = Vec::with_capacity(self.history.len() + usize::from(self.truncated));
        if self.truncated {
            history.push(AgentViewEvent::Notice(
                "Earlier subagent activity omitted".into(),
            ));
        }
        history.extend(self.history.iter().cloned());
        self.subscribers
            .retain(|subscriber| !subscriber.is_closed());
        let (sender, updates) = mpsc::unbounded_channel();
        self.subscribers.push(sender);
        SubagentTranscript { history, updates }
    }
}

struct PendingNotification {
    id: String,
    name: String,
    model: String,
    thinking_effort: Option<String>,
    state: SubagentRunState,
    summary: String,
    completion_reason: Option<&'static str>,
}

struct SubagentEntry {
    id: String,
    name: String,
    model: String,
    thinking_effort: Option<String>,
    tools: Vec<String>,
    state: SubagentRunState,
    detail: Option<String>,
    steps: usize,
    accumulated_tokens: usize,
    current_turn_tokens: usize,
    recent_activity: VecDeque<String>,
    /// Call ids already written into `recent_activity`. The agent announces
    /// every call twice — running, then finished — and a batch of parallel
    /// calls restarts the whole run per round, so the label alone cannot tell
    /// a repeat from a second call.
    recorded_calls: HashSet<String>,
    last_output: Option<String>,
    last_error: Option<String>,
    completion_reason: Option<&'static str>,
    transcript: TranscriptLog,
    report_to_main: bool,
    cmd_tx: mpsc::Sender<ActorCmd>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

impl SubagentEntry {
    fn to_view(&self) -> SubagentView {
        SubagentView {
            id: self.id.clone(),
            name: self.name.clone(),
            model: self.model.clone(),
            thinking_effort: self.thinking_effort.clone(),
            state: self.state,
            detail: self.detail.clone(),
        }
    }

    fn to_snapshot(&self) -> SubagentSnapshot {
        SubagentSnapshot {
            id: self.id.clone(),
            name: self.name.clone(),
            model: self.model.clone(),
            thinking_effort: self.thinking_effort.clone(),
            tools: self.tools.clone(),
            state: self.state,
            detail: self.detail.clone(),
            steps: self.steps,
            total_tokens: self
                .accumulated_tokens
                .saturating_add(self.current_turn_tokens),
            recent_activity: self.recent_activity.iter().cloned().collect(),
            last_output: self.last_output.clone(),
            last_error: self.last_error.clone(),
            completion_reason: self.completion_reason,
        }
    }

    fn push_activity(&mut self, item: String) {
        if self.recent_activity.len() >= MAX_RECENT_ACTIVITY {
            self.recent_activity.pop_front();
        }
        self.recent_activity.push_back(item);
    }
}

#[derive(Default)]
struct ManagerState {
    session_id: Option<String>,
    next_id: u64,
    order: Vec<String>,
    agents: HashMap<String, SubagentEntry>,
    pending_notifications: Vec<PendingNotification>,
}

pub struct SubagentManager {
    catalog: ToolCatalog,
    llm: LlmService,
    ctx: Ctx,
    main_turn_active: AtomicBool,
    state: Mutex<ManagerState>,
    changed_tx: watch::Sender<u64>,
}

#[derive(Clone)]
pub struct SubagentManagerService(pub Arc<SubagentManager>);

impl SubagentManager {
    pub fn new(catalog: ToolCatalog, llm: LlmService, ctx: Ctx) -> Arc<Self> {
        let (changed_tx, _) = watch::channel(0_u64);
        Arc::new(Self {
            catalog,
            llm,
            ctx,
            main_turn_active: AtomicBool::new(false),
            state: Mutex::new(ManagerState::default()),
            changed_tx,
        })
    }

    pub fn delegatable_catalog(&self) -> Vec<(String, String)> {
        self.catalog.delegatable_catalog(NON_DELEGATABLE_TOOLS)
    }

    pub fn set_main_turn_active(&self, active: bool) {
        self.main_turn_active.store(active, Ordering::SeqCst);
        if !active {
            self.maybe_wake_main_agent();
        }
    }

    /// Spawns a stateful depth-1 subagent actor in the background and returns
    /// its initial snapshot immediately.
    pub fn spawn(self: &Arc<Self>, spec: SpawnSpec) -> anyhow::Result<SubagentSnapshot> {
        let name = spec.name.trim().to_owned();
        anyhow::ensure!(!name.is_empty(), "subagent name must not be empty");
        let prompt = spec.prompt.trim().to_owned();
        anyhow::ensure!(!prompt.is_empty(), "subagent prompt must not be empty");

        let requested_tools: Vec<String> = match spec.tools {
            Some(list) => list,
            None => DEFAULT_SUBAGENT_TOOLS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        };
        let tool_sink = self
            .catalog
            .subset(&requested_tools, NON_DELEGATABLE_TOOLS)?;

        let model = self.llm.0.spawn_model(spec.model.as_deref())?;
        if let Some(effort) = spec.reasoning_effort {
            model.set_thinking_effort(effort)?;
        }

        let model_name = model.name().to_owned();
        let thinking_effort = model.thinking_effort().map(str::to_owned);
        let max_requests = match spec.max_requests {
            Some(0) => anyhow::bail!("`max_requests` must be greater than 0 when specified"),
            other => other,
        };

        let granted_names: Vec<String> = requested_tools
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();

        let (cmd_tx, cmd_rx) = mpsc::channel::<ActorCmd>(16);
        let cancel = CancellationToken::new();

        let prompt = UserInput::from(prompt);
        let mut transcript = TranscriptLog::default();
        transcript.push(AgentViewEvent::Prompt(prompt.display()));

        // Pre-queue the initial prompt before spawning the actor task.
        cmd_tx
            .try_send(ActorCmd::RunPrompt(prompt))
            .map_err(|_| anyhow::anyhow!("failed to enqueue initial subagent prompt"))?;

        // Insert the entry into `guard.agents` BEFORE releasing the lock so
        // even an instantaneously finishing actor cannot observe a missing id.
        let snapshot = {
            let mut guard = self.state.lock();
            guard.next_id += 1;
            let id = format!("sa_{}", guard.next_id);

            let system_prompt = build_subagent_system_prompt(&name, &granted_names);
            let manager = Arc::clone(self);
            let actor_id = id.clone();
            let actor_cancel = cancel.clone();
            // Spawn through the plugin's fiber so the actor is torn down with
            // it: chorda aborts tracked tasks on fiber disposal, which is the
            // only cleanup that can reach an actor whose Arc reference cycle
            // would otherwise keep the manager alive.
            let task = self
                .ctx
                .spawn(async move {
                    run_actor(
                        manager,
                        actor_id,
                        model,
                        tool_sink,
                        system_prompt,
                        max_requests,
                        cmd_rx,
                        actor_cancel,
                    )
                    .await;
                })
                .ok_or_else(|| anyhow::anyhow!("subagent plugin fiber is disposed"))?;

            let entry = SubagentEntry {
                id: id.clone(),
                name,
                model: model_name,
                thinking_effort,
                tools: granted_names,
                state: SubagentRunState::Running,
                detail: Some("starting...".to_owned()),
                steps: 0,
                accumulated_tokens: 0,
                current_turn_tokens: 0,
                recent_activity: VecDeque::new(),
                recorded_calls: HashSet::new(),
                last_output: None,
                last_error: None,
                completion_reason: None,
                transcript,
                report_to_main: true,
                cmd_tx,
                cancel,
                task,
            };
            let snap = entry.to_snapshot();
            guard.order.push(id.clone());
            guard.agents.insert(id, entry);
            snap
        };

        self.notify_change();
        Ok(snapshot)
    }

    pub fn status(&self, id: Option<&str>) -> anyhow::Result<Vec<SubagentSnapshot>> {
        let guard = self.state.lock();
        if let Some(id) = id.map(str::trim).filter(|s| !s.is_empty()) {
            let entry = guard
                .agents
                .get(id)
                .ok_or_else(|| anyhow::anyhow!("unknown subagent id {id:?}"))?;
            return Ok(vec![entry.to_snapshot()]);
        }

        Ok(guard
            .order
            .iter()
            .filter_map(|id| guard.agents.get(id).map(SubagentEntry::to_snapshot))
            .collect())
    }

    pub fn subscribe_transcript(&self, id: &str) -> anyhow::Result<SubagentTranscript> {
        let mut guard = self.state.lock();
        let entry = guard
            .agents
            .get_mut(id)
            .ok_or_else(|| anyhow::anyhow!("unknown subagent id {id:?}"))?;
        Ok(entry.transcript.subscribe())
    }

    /// Sends a follow-up assigned by the main agent. Its result is reported
    /// through the normal main-agent notification path.
    pub async fn send(&self, id: &str, message: String) -> anyhow::Result<SubagentSnapshot> {
        self.enqueue(id, message.trim().into(), true)
    }

    /// Resume the same actor from a frontend tab. Direct conversations don't
    /// wake the main agent or inject their replies into its model context.
    pub fn send_user_prompt(
        &self,
        id: &str,
        prompt: UserInput,
    ) -> anyhow::Result<SubagentSnapshot> {
        self.enqueue(id, prompt, false)
    }

    fn enqueue(
        &self,
        id: &str,
        prompt: UserInput,
        report_to_main: bool,
    ) -> anyhow::Result<SubagentSnapshot> {
        let id = id.trim();
        anyhow::ensure!(!id.is_empty(), "subagent id must not be empty");
        anyhow::ensure!(!prompt.is_empty(), "message must not be empty");
        let display = prompt.display();
        let snapshot = {
            let mut guard = self.state.lock();
            let entry = guard
                .agents
                .get_mut(id)
                .ok_or_else(|| anyhow::anyhow!("unknown subagent id {id:?}"))?;
            anyhow::ensure!(
                entry.state != SubagentRunState::Running,
                "subagent {id:?} ({}) is currently running; wait for it or inspect its status first",
                entry.name
            );
            anyhow::ensure!(
                entry.state != SubagentRunState::Cancelled,
                "subagent {id:?} ({}) was cancelled and cannot be resumed",
                entry.name
            );
            // A settled actor has no queued turn. Keep enqueue, status and
            // the prompt event under one lock so worker events cannot get ahead.
            entry
                .cmd_tx
                .try_send(ActorCmd::RunPrompt(prompt))
                .map_err(|error| {
                    let reason = match error {
                        mpsc::error::TrySendError::Closed(_) => "actor has already exited",
                        mpsc::error::TrySendError::Full(_) => "actor queue is full",
                    };
                    anyhow::anyhow!("subagent {id:?} ({}): {reason}", entry.name)
                })?;
            entry.report_to_main = report_to_main;
            entry.state = SubagentRunState::Running;
            entry.detail = Some("resuming...".to_owned());
            entry.last_error = None;
            entry.last_output = None;
            entry.completion_reason = None;
            entry.transcript.push(AgentViewEvent::Prompt(display));
            entry.to_snapshot()
        };
        self.notify_change();
        Ok(snapshot)
    }

    fn record_view(&self, id: &str, event: AgentViewEvent) {
        if let Some(entry) = self.state.lock().agents.get_mut(id) {
            entry.transcript.push(event);
        }
    }

    /// Waits for the targeted (or all currently tracked) subagents to settle.
    /// Returns immediately if any watched subagent *enters* `Error` (even in
    /// `WaitMode::All`) so the main agent can react right away; an agent that
    /// was already in `Error` when the call started does not, because one dead
    /// sibling must not make waits on the live ones return instantly.
    ///
    /// The reason is `all_settled` / `settled` / `error_detected` / `timeout` /
    /// `removed` — the last one when the target set shrank while waiting (e.g.
    /// a concurrent `subagent_kill`) so the call returns instead of burning the
    /// timeout on ids that no longer exist.
    pub async fn wait(
        &self,
        ids: Option<Vec<String>>,
        mode: WaitMode,
        timeout: Duration,
    ) -> anyhow::Result<WaitOutcome> {
        let explicit_ids: Option<Vec<String>> = {
            let guard = self.state.lock();
            let trimmed: Vec<String> = ids
                .unwrap_or_default()
                .into_iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            for id in &trimmed {
                anyhow::ensure!(
                    guard.agents.contains_key(id),
                    "unknown subagent id {id:?}"
                );
            }
            (!trimmed.is_empty()).then_some(trimmed)
        };

        if explicit_ids.is_none() && self.state.lock().order.is_empty() {
            return Ok(WaitOutcome {
                reason: "no_subagents",
                timed_out: false,
                has_error: false,
                agents: Vec::new(),
            });
        }

        // An error that predates this call is a state, not a failure of this
        // wait: only the transition into `Error` while waiting is worth an
        // early return, otherwise one dead sibling would abort every wait that
        // covers it and the caller could never block on the live ones.
        let preexisting_errors: HashSet<String> = {
            let guard = self.state.lock();
            guard
                .agents
                .iter()
                .filter(|(_, entry)| entry.state == SubagentRunState::Error)
                .map(|(id, _)| id.clone())
                .collect()
        };

        let mut rx = self.changed_tx.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        let mut waited = false;

        loop {
            // Re-resolve the target set every iteration: killing an agent must
            // not leave the wait spinning on an id that no longer exists.
            let target_ids: Vec<String> = match &explicit_ids {
                Some(ids) => ids.clone(),
                None => self.state.lock().order.clone(),
            };

            let survivors: Vec<String> = {
                let guard = self.state.lock();
                target_ids
                    .iter()
                    .filter(|id| guard.agents.contains_key(id.as_str()))
                    .cloned()
                    .collect()
            };

            if survivors.len() != target_ids.len() || survivors.is_empty() {
                self.acknowledge_notifications(&survivors);
                return Ok(WaitOutcome {
                    reason: if waited { "removed" } else { "no_subagents" },
                    timed_out: false,
                    has_error: false,
                    agents: self.snapshots_for(&survivors),
                });
            }

            if let Some(outcome) = self.evaluate_wait(&survivors, mode, &preexisting_errors) {
                self.acknowledge_notifications(&survivors);
                return Ok(outcome);
            }

            let wait_res = tokio::time::timeout_at(deadline, rx.changed()).await;
            waited = true;
            match wait_res {
                Ok(Ok(())) => continue,
                Ok(Err(_)) | Err(_) => {
                    let snapshots = self.snapshots_for(&target_ids);
                    let has_error = snapshots.iter().any(|s| s.state == SubagentRunState::Error);
                    return Ok(WaitOutcome {
                        reason: "timeout",
                        timed_out: true,
                        has_error,
                        agents: snapshots,
                    });
                }
            }
        }
    }

    /// Cancels and removes one subagent (`id`) or all subagents (`"all"`).
    pub fn kill(&self, target: &str) -> anyhow::Result<Vec<String>> {
        let target = target.trim();
        anyhow::ensure!(!target.is_empty(), "subagent id must not be empty");
        let mut killed = Vec::new();
        {
            let mut guard = self.state.lock();
            if target == "all" {
                for id in std::mem::take(&mut guard.order) {
                    if let Some(entry) = guard.agents.remove(&id) {
                        entry.cancel.cancel();
                        entry.task.abort();
                        killed.push(id);
                    }
                }
                guard.pending_notifications.clear();
            } else {
                let entry = guard
                    .agents
                    .remove(target)
                    .ok_or_else(|| anyhow::anyhow!("unknown subagent id {target:?}"))?;
                guard.order.retain(|id| id != target);
                guard.pending_notifications.retain(|n| n.id != target);
                entry.cancel.cancel();
                entry.task.abort();
                killed.push(target.to_owned());
            }
        }

        self.notify_change();
        Ok(killed)
    }

    pub(crate) fn bind_session(&self, session_id: String) {
        self.clear_all();
        self.state.lock().session_id = Some(session_id);
    }

    /// Cancels and clears every subagent on a session transition or exit.
    pub fn clear_all(&self) {
        let _ = self.kill("all");
    }

    /// Drains any undelivered completion/error notifications formatted as one
    /// concise XML block for injection before the main agent's next request.
    pub fn drain_notification_block(&self) -> Option<String> {
        let notes = self.drain_notifications();
        if notes.is_empty() {
            return None;
        }
        Some(format_notifications(&notes))
    }

    fn drain_notifications(&self) -> Vec<PendingNotification> {
        let mut guard = self.state.lock();
        std::mem::take(&mut guard.pending_notifications)
    }

    fn restore_notifications(&self, notes: Vec<PendingNotification>) {
        if notes.is_empty() {
            return;
        }
        let mut guard = self.state.lock();
        let existing = std::mem::take(&mut guard.pending_notifications);
        for note in notes {
            let still_tracked = guard.agents.contains_key(&note.id);
            let superseded = existing.iter().any(|e| e.id == note.id);
            if still_tracked && !superseded {
                guard.pending_notifications.push(note);
            }
        }
        guard.pending_notifications.extend(existing);
    }

    pub fn current_views(&self) -> Vec<SubagentView> {
        let guard = self.state.lock();
        guard
            .order
            .iter()
            .filter_map(|id| guard.agents.get(id).map(SubagentEntry::to_view))
            .collect()
    }

    fn evaluate_wait(
        &self,
        target_ids: &[String],
        mode: WaitMode,
        preexisting_errors: &HashSet<String>,
    ) -> Option<WaitOutcome> {
        let snapshots = self.snapshots_for(target_ids);
        let has_error = snapshots
            .iter()
            .any(|s| s.state == SubagentRunState::Error && !preexisting_errors.contains(&s.id));
        if has_error {
            return Some(WaitOutcome {
                reason: "error_detected",
                timed_out: false,
                has_error: true,
                agents: snapshots,
            });
        }

        let any_settled = snapshots
            .iter()
            .any(|s| s.state != SubagentRunState::Running);
        let all_settled = snapshots
            .iter()
            .all(|s| s.state != SubagentRunState::Running);

        match mode {
            WaitMode::Any if any_settled => Some(WaitOutcome {
                reason: "settled",
                timed_out: false,
                has_error: false,
                agents: snapshots,
            }),
            WaitMode::All if all_settled => Some(WaitOutcome {
                reason: "all_settled",
                timed_out: false,
                has_error: false,
                agents: snapshots,
            }),
            _ => None,
        }
    }

    fn snapshots_for(&self, target_ids: &[String]) -> Vec<SubagentSnapshot> {
        let guard = self.state.lock();
        target_ids
            .iter()
            .filter_map(|id| guard.agents.get(id).map(SubagentEntry::to_snapshot))
            .collect()
    }

    fn acknowledge_notifications(&self, target_ids: &[String]) {
        let mut guard = self.state.lock();
        guard
            .pending_notifications
            .retain(|n| !target_ids.iter().any(|id| id == &n.id));
    }

    fn notify_change(&self) {
        let next = self.changed_tx.borrow().wrapping_add(1);
        let _ = self.changed_tx.send(next);
        self.broadcast_views();
    }

    fn broadcast_views(&self) {
        if let Some(view_events) = self.ctx.get::<ViewEvents>() {
            view_events.broadcast(AgentViewEvent::Subagents(self.current_views()));
        }
    }

    fn record_tool_progress(&self, id: &str, call_id: &str, detail: String, started: bool) {
        {
            let mut guard = self.state.lock();
            if let Some(entry) = guard.agents.get_mut(id) {
                if started {
                    entry.steps += 1;
                }
                entry.detail = Some(truncate_chars(&detail, MAX_DETAIL_CHARS));
                if entry.recorded_calls.insert(call_id.to_owned()) {
                    entry.push_activity(detail);
                }
            }
        }
        self.notify_change();
    }

    fn record_tokens(&self, id: &str, turn_tokens: usize) {
        let mut guard = self.state.lock();
        if let Some(entry) = guard.agents.get_mut(id) {
            entry.current_turn_tokens = entry.current_turn_tokens.max(turn_tokens);
        }
    }

    fn finish_turn(
        &self,
        id: &str,
        state: SubagentRunState,
        output: Option<String>,
        error: Option<String>,
    ) {
        self.finish_turn_with_reason(id, state, output, error, None);
    }

    fn finish_turn_with_reason(
        &self,
        id: &str,
        state: SubagentRunState,
        output: Option<String>,
        error: Option<String>,
        reason: Option<&'static str>,
    ) {
        let queued_notification = {
            let mut guard = self.state.lock();
            let Some(entry) = guard.agents.get_mut(id) else {
                tracing::debug!(event = "subagent.finish_turn.unknown_id", id);
                return;
            };
            entry.accumulated_tokens = entry
                .accumulated_tokens
                .saturating_add(entry.current_turn_tokens);
            entry.current_turn_tokens = 0;
            entry.state = state;
            entry.completion_reason = reason.or(match state {
                SubagentRunState::Idle | SubagentRunState::Completed => Some("completed"),
                SubagentRunState::Cancelled => Some("cancelled"),
                SubagentRunState::Error | SubagentRunState::Running => None,
            });
            let report_to_main = entry.report_to_main;
            let notification = match state {
                SubagentRunState::Error => {
                    let msg = error.unwrap_or_else(|| "subagent failed".to_owned());
                    // A turn can fail *after* producing text (a budget cut, a
                    // panic mid-answer). The text is still real context the
                    // main agent may want to resume from, so keep it alongside
                    // the error instead of throwing it away.
                    if let Some(text) = output.filter(|text| !text.trim().is_empty()) {
                        entry.last_output = Some(truncate_chars(&text, MAX_OUTPUT_SNIPPET_CHARS));
                    }
                    entry.detail = Some(truncate_chars(&msg, MAX_DETAIL_CHARS));
                    entry.last_error = Some(msg.clone());
                    entry.push_activity(format!("ERROR: {}", truncate_chars(&msg, 120)));
                    entry.transcript.push(AgentViewEvent::TurnFinished {
                        completed: false,
                        error: Some(msg.clone()),
                    });
                    Some(PendingNotification {
                        id: entry.id.clone(),
                        name: entry.name.clone(),
                        model: entry.model.clone(),
                        thinking_effort: entry.thinking_effort.clone(),
                        state,
                        summary: msg,
                        completion_reason: entry.completion_reason,
                    })
                }
                SubagentRunState::Idle | SubagentRunState::Completed => {
                    entry.detail = None;
                    let text = output.unwrap_or_default();
                    let clipped = truncate_chars(&text, MAX_OUTPUT_SNIPPET_CHARS);
                    entry.last_output = Some(clipped.clone());
                    entry.last_error = None;
                    entry.transcript.push(AgentViewEvent::TurnFinished {
                        completed: true,
                        error: None,
                    });
                    Some(PendingNotification {
                        id: entry.id.clone(),
                        name: entry.name.clone(),
                        model: entry.model.clone(),
                        thinking_effort: entry.thinking_effort.clone(),
                        state: SubagentRunState::Idle,
                        summary: truncate_chars(&clipped, 2_000),
                        completion_reason: entry.completion_reason,
                    })
                }
                SubagentRunState::Cancelled => {
                    entry.detail = Some("cancelled".to_owned());
                    entry.transcript.push(AgentViewEvent::TurnFinished {
                        completed: false,
                        error: Some("subagent cancelled".into()),
                    });
                    None
                }
                SubagentRunState::Running => None,
            };
            if report_to_main && let Some(note) = notification {
                guard.pending_notifications.retain(|n| n.id != id);
                guard.pending_notifications.push(note);
                true
            } else {
                false
            }
        };

        self.notify_change();
        if queued_notification {
            self.maybe_wake_main_agent();
        }
    }

    fn maybe_wake_main_agent(&self) {
        if self.main_turn_active.load(Ordering::SeqCst) {
            return;
        }
        let Some(sender) = self.ctx.get::<LoopCommandSender>() else {
            return;
        };
        let (session_id, notes) = {
            let mut state = self.state.lock();
            let Some(session_id) = state.session_id.clone() else {
                return;
            };
            (session_id, std::mem::take(&mut state.pending_notifications))
        };
        if notes.is_empty() {
            return;
        }
        let text = format_notifications(&notes);
        if let Err(error) = sender.try_send(AgentCommand::SystemWakeup { session_id, text }) {
            tracing::warn!(event = "subagent.wakeup.failed", error = error.to_string(),);
            // Put undelivered notifications back so they are not lost and can
            // still be injected before the next request or wakeup.
            self.restore_notifications(notes);
        }
    }
}

/// Ensures an unwinding panic inside a subagent actor never leaves its entry
/// stuck in `Running` silently.
struct ActorPanicGuard {
    manager: Arc<SubagentManager>,
    id: String,
    disarmed: bool,
}

impl ActorPanicGuard {
    fn new(manager: Arc<SubagentManager>, id: String) -> Self {
        Self {
            manager,
            id,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for ActorPanicGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let stuck_running = {
            let guard = self.manager.state.lock();
            guard
                .agents
                .get(&self.id)
                .is_some_and(|e| e.state == SubagentRunState::Running)
        };
        if stuck_running {
            tracing::error!(event = "subagent.actor.panicked", id = %self.id);
            self.manager.finish_turn(
                &self.id,
                SubagentRunState::Error,
                None,
                Some("subagent task terminated unexpectedly (panicked)".to_owned()),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_actor(
    manager: Arc<SubagentManager>,
    id: String,
    model: Box<dyn Model>,
    tool_sink: h_core::tool::ToolSink,
    system_prompt: String,
    max_requests: Option<usize>,
    mut cmd_rx: mpsc::Receiver<ActorCmd>,
    cancel: CancellationToken,
) {
    let mut panic_guard = ActorPanicGuard::new(Arc::clone(&manager), id.clone());

    let mut agent = Agent::new(model);
    agent
        .with_archiving(false)
        .with_system_prompt(system_prompt);
    if let Some(limit) = max_requests {
        agent.with_max_requests(limit);
    }
    agent.adopt_tools(&tool_sink);

    if let Err(error) = agent.initialize() {
        manager.finish_turn(
            &id,
            SubagentRunState::Error,
            None,
            Some(format!("failed to initialize subagent: {error}")),
        );
        panic_guard.disarm();
        return;
    }

    loop {
        let cmd = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            cmd = cmd_rx.recv() => match cmd {
                Some(cmd) => cmd,
                None => break,
            },
        };

        let ActorCmd::RunPrompt(prompt) = cmd;
        let mut events = agent.subscribe_view();

        let collector_mgr = Arc::clone(&manager);
        let collector_id = id.clone();
        let collector = tokio::spawn(async move {
            let mut current_text = String::new();
            let mut final_text = String::new();
            let mut turn_error: Option<String> = None;
            let mut completed_ok = false;

            while let Some(event) = events.recv().await {
                if matches!(
                    event,
                    AgentViewEvent::TurnStart
                        | AgentViewEvent::TextDelta(_)
                        | AgentViewEvent::Search(_)
                        | AgentViewEvent::Tool(_)
                        | AgentViewEvent::Completed
                        | AgentViewEvent::Notice(_)
                        | AgentViewEvent::ContextCompacted
                ) {
                    collector_mgr.record_view(&collector_id, event.clone());
                }
                match event {
                    AgentViewEvent::TextDelta(delta) => current_text.push_str(&delta),
                    AgentViewEvent::Completed => {
                        if !current_text.is_empty() {
                            final_text = std::mem::take(&mut current_text);
                        }
                    }
                    AgentViewEvent::Tool(pres) => {
                        let target = pres.target.as_deref().unwrap_or("");
                        let detail = if target.is_empty() {
                            pres.name.clone()
                        } else {
                            format!("{}({})", pres.name, target)
                        };
                        let is_running =
                            matches!(pres.status, h_core::tool::ToolCallStatus::Running);
                        collector_mgr.record_tool_progress(
                            &collector_id,
                            pres.call_id.as_str(),
                            detail,
                            is_running,
                        );
                    }
                    AgentViewEvent::TokenUsage {
                        turn: Some(tokens), ..
                    } => {
                        collector_mgr.record_tokens(&collector_id, tokens);
                    }
                    AgentViewEvent::Err(err) => {
                        turn_error = Some(err);
                    }
                    AgentViewEvent::TurnFinished { completed, error } => {
                        completed_ok = completed;
                        if error.is_some() {
                            turn_error = error;
                        }
                        if !current_text.is_empty() && final_text.is_empty() {
                            final_text = std::mem::take(&mut current_text);
                        }
                        break;
                    }
                    _ => {}
                }
            }

            (final_text, completed_ok, turn_error)
        });

        let turn_result = agent.continue_turn(prompt, cancel.child_token()).await;
        let collected = collector.await.unwrap_or_else(|_| (String::new(), false, None));

        if cancel.is_cancelled() {
            manager.finish_turn(&id, SubagentRunState::Cancelled, None, None);
            break;
        }

        match turn_result {
            Ok(()) => {
                let (final_text, completed_ok, turn_error) = collected;
                if let Some(err) = turn_error {
                    manager.finish_turn(&id, SubagentRunState::Error, None, Some(err));
                } else if !completed_ok {
                    // `completed` means the model reached a final answer, not
                    // that it emitted some text: a turn cut off after one
                    // request still has a preamble sitting in `final_text`, and
                    // reporting that as a finished turn would let a truncated
                    // subagent look successful.
                    let (msg, reason) = match max_requests {
                        Some(limit) => (
                            format!(
                                "subagent stopped without a final answer: the explicit max_requests={limit} budget was exhausted before it reported back"
                            ),
                            Some("max_requests"),
                        ),
                        None => (
                            "subagent stopped without a final answer".to_owned(),
                            Some("no_final_answer"),
                        ),
                    };
                    let partial = Some(final_text).filter(|text| !text.trim().is_empty());
                    manager.finish_turn_with_reason(
                        &id,
                        SubagentRunState::Error,
                        partial,
                        Some(msg),
                        reason,
                    );
                } else {
                    manager.finish_turn(&id, SubagentRunState::Idle, Some(final_text), None);
                }
            }
            Err(error) => {
                manager.finish_turn(&id, SubagentRunState::Error, None, Some(error.to_string()));
            }
        }
    }

    panic_guard.disarm();
}

fn build_subagent_system_prompt(name: &str, tools: &[String]) -> String {
    let tool_list = if tools.is_empty() {
        "(none — pure reasoning)".to_owned()
    } else {
        tools.join(", ")
    };
    format!(
        "You are subagent `{name}`, a focused worker spawned by the primary coding agent.\n\
         Your job is to execute the assigned task thoroughly within your isolated context and report back a concise, evidence-backed summary (file paths, symbols, findings, or changes made).\n\
         Granted tools: {tool_list}.\n\
         Rules:\n\
         - Stay strictly within the assigned task scope.\n\
         - Do not ask the user interactive questions; if blocked or missing a tool, state clearly what blocked you in your final response.\n\
         - Be concise and structured in your final answer so the primary agent can act immediately."
    )
}

fn format_notifications(notes: &[PendingNotification]) -> String {
    let mut out = String::from("<subagent_notifications>\n");
    for note in notes {
        let model_label = match &note.thinking_effort {
            Some(effort) => format!("{} · {}", note.model, effort),
            None => note.model.clone(),
        };
        let state_str = match note.state {
            SubagentRunState::Running => "running",
            SubagentRunState::Idle => "idle",
            SubagentRunState::Completed => "completed",
            SubagentRunState::Error => "error",
            SubagentRunState::Cancelled => "cancelled",
        };
        let reason = note
            .completion_reason
            .map(|reason| format!(" reason=\"{reason}\""))
            .unwrap_or_default();
        out.push_str(&format!(
            "  <subagent id=\"{}\" name=\"{}\" model=\"{}\" state=\"{}\"{}>\n{}\n  </subagent>\n",
            note.id, note.name, model_label, state_str, reason, note.summary
        ));
    }
    out.push_str("</subagent_notifications>");
    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let clean = text.replace(['\r', '\n'], " ");
    let mut chars = clean.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

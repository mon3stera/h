//! Per-session runtime state and [`ContextProjector`] implementation.
//!
//! Coordinates `§N§` paragraph numbering, `ctx_reduce`/`ctx_expand` state,
//! active `[c1..ck]` compartments, and `<project_memories>` injection so both
//! token accounting and provider requests observe the exact same projected
//! context window:
//!
//! `[static system][<project_memories>][c1]...[ck][raw tail with §N§]`

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use chrono::Utc;
use h_core::{
    context::Message,
    input::{InputPart, UserInput},
    pipeline::{ContextProjection, ContextProjector},
};
use parking_lot::Mutex;

use crate::{
    config::MagicContextConfig,
    db::{CompartmentRow, Db, NewCompartment, ParagraphRow},
    recall::RecallEngine,
};

/// A raw conversation slice ready to feed into the Organizer, with paragraphs
/// marked via `ctx_reduce` omitted.
#[derive(Clone, Debug)]
pub struct RawSnapshot {
    pub start_seq: i64,
    pub end_seq: i64,
    pub messages: Vec<(i64, Message)>,
}

struct ActiveSession {
    session_id: String,
    next_seq: i64,
    /// Maps canonical history index -> assigned `§N§`, or `None` for
    /// non-paragraph messages (`System`, `Reasoning`, `Compaction`).
    canonical_to_seq: Vec<Option<i64>>,
    /// Persisted paragraph rows loaded on `--resume`, paired in order with
    /// canonical messages during the initial post-resume sync.
    resumed_seqs: Vec<i64>,
    resumed_cursor: usize,
    reduced: BTreeSet<i64>,
    compartments: Vec<CompartmentRow>,
    compacted_until_seq: i64,
    memory_xml: String,
}

impl ActiveSession {
    fn empty() -> Self {
        Self {
            session_id: String::new(),
            next_seq: 1,
            canonical_to_seq: Vec::new(),
            resumed_seqs: Vec::new(),
            resumed_cursor: 0,
            reduced: BTreeSet::new(),
            compartments: Vec::new(),
            compacted_until_seq: 0,
            memory_xml: String::new(),
        }
    }
}

/// Shared session state backing `ContextProjector`, `ctx_reduce`/`ctx_expand`,
/// and async Compartment compaction.
pub struct SessionRuntime {
    db: Db,
    recall: RecallEngine,
    config: MagicContextConfig,
    scope_path: String,
    generation: AtomicU64,
    inner: Mutex<ActiveSession>,
}

impl SessionRuntime {
    pub fn new(
        db: Db,
        recall: RecallEngine,
        config: MagicContextConfig,
        scope_path: impl Into<String>,
    ) -> anyhow::Result<Self> {
        let scope_path = scope_path.into();
        let initial_memories = recall.build_injected_memories(&scope_path, Utc::now())?;
        let mut active = ActiveSession::empty();
        active.memory_xml = initial_memories.xml;

        Ok(Self {
            db,
            recall,
            config,
            scope_path,
            generation: AtomicU64::new(1),
            inner: Mutex::new(active),
        })
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    pub fn recall(&self) -> &RecallEngine {
        &self.recall
    }

    pub fn config(&self) -> &MagicContextConfig {
        &self.config
    }

    pub fn scope_path(&self) -> &str {
        &self.scope_path
    }

    pub fn current_session_id(&self) -> String {
        self.inner.lock().session_id.clone()
    }

    pub fn current_memory_xml(&self) -> String {
        self.inner.lock().memory_xml.clone()
    }

    pub fn compacted_until_seq(&self) -> i64 {
        self.inner.lock().compacted_until_seq
    }

    pub fn reduced_set(&self) -> BTreeSet<i64> {
        self.inner.lock().reduced.clone()
    }

    pub fn next_compartment_seq(&self) -> i64 {
        let guard = self.inner.lock();
        let max_active = guard.compartments.iter().map(|c| c.seq).max().unwrap_or(0);
        // Also check archived compartments in SQLite so seq stays strictly monotonic.
        let max_db = self
            .db
            .load_compartments(&guard.session_id, true)
            .ok()
            .and_then(|rows| rows.into_iter().map(|c| c.seq).max())
            .unwrap_or(0);
        max_active.max(max_db) + 1
    }

    /// Loads up to `limit` most recent compartments (including archived ones)
    /// for organizer continuity reference, ordered oldest-to-newest among the
    /// recent window.
    pub fn recent_compartments(&self, session_id: &str, limit: usize) -> Vec<CompartmentRow> {
        if limit == 0 {
            return Vec::new();
        }
        let mut all = self
            .db
            .load_compartments(session_id, true)
            .unwrap_or_default();
        if all.len() > limit {
            all = all.split_off(all.len() - limit);
        }
        all
    }

    /// Binds to a session (fresh startup, `/clear`, or `--resume`), loading any
    /// persisted paragraphs and active compartments from SQLite and refreshing
    /// `<project_memories>`.
    pub fn bind_session(&self, session_id: &str) -> anyhow::Result<()> {
        let mut guard = self.inner.lock();
        if guard.session_id == session_id {
            return Ok(());
        }
        self.bind_session_locked(&mut guard, session_id)
    }

    fn bind_session_locked(
        &self,
        state: &mut ActiveSession,
        session_id: &str,
    ) -> anyhow::Result<()> {
        let _ = self
            .db
            .upsert_session(session_id, &self.scope_path, "idle", false);

        let paragraphs = self.db.load_paragraphs(session_id).unwrap_or_default();
        let all_compartments = self
            .db
            .load_compartments(session_id, true)
            .unwrap_or_default();

        let next_seq = paragraphs.iter().map(|p| p.seq).max().unwrap_or(0) + 1;
        let reduced: BTreeSet<i64> = paragraphs
            .iter()
            .filter(|p| p.reduced)
            .map(|p| p.seq)
            .collect();
        let resumed_seqs: Vec<i64> = paragraphs.iter().map(|p| p.seq).collect();
        let compacted_until_seq = all_compartments
            .iter()
            .map(|c| c.end_paragraph)
            .max()
            .unwrap_or(0);
        let active_compartments: Vec<CompartmentRow> = all_compartments
            .into_iter()
            .filter(|c| !c.archived)
            .collect();

        let memory_xml = self
            .recall
            .build_injected_memories(&self.scope_path, Utc::now())
            .map(|injected| injected.xml)
            .unwrap_or_default();

        *state = ActiveSession {
            session_id: session_id.to_owned(),
            next_seq,
            canonical_to_seq: Vec::new(),
            resumed_seqs,
            resumed_cursor: 0,
            reduced,
            compartments: active_compartments,
            compacted_until_seq,
            memory_xml,
        };
        self.bump_generation();
        Ok(())
    }

    /// Marks the requested paragraph numbers as reduced in memory and SQLite so
    /// the Organizer omits them during compaction. Does not mutate the active
    /// conversation context (preserving KV cache).
    pub fn reduce_paragraphs(&self, seqs: &[i64]) -> anyhow::Result<(String, Vec<i64>)> {
        let mut guard = self.inner.lock();
        anyhow::ensure!(
            !guard.session_id.is_empty(),
            "no active session is bound yet"
        );
        let session_id = guard.session_id.clone();

        let max_valid = guard.next_seq - 1;
        let valid: Vec<i64> = seqs
            .iter()
            .copied()
            .filter(|&seq| seq >= 1 && seq <= max_valid)
            .collect();

        if !valid.is_empty() {
            self.db.mark_paragraphs_reduced(&session_id, &valid)?;
            for &seq in &valid {
                guard.reduced.insert(seq);
            }
        }

        Ok((session_id, valid))
    }

    /// Reads verbatim original paragraph text from SQLite for `seqs`, even if
    /// the paragraphs were previously reduced or compacted into a compartment.
    pub fn expand_paragraphs(
        &self,
        seqs: &[i64],
    ) -> anyhow::Result<(String, Vec<ParagraphRow>, Vec<i64>)> {
        let session_id = self.inner.lock().session_id.clone();
        anyhow::ensure!(!session_id.is_empty(), "no active session is bound yet");

        let rows = self.db.load_paragraphs_by_seqs(&session_id, seqs)?;
        let found: HashSet<i64> = rows.iter().map(|r| r.seq).collect();
        let missing: Vec<i64> = seqs
            .iter()
            .copied()
            .filter(|seq| !found.contains(seq))
            .collect();

        Ok((session_id, rows, missing))
    }

    /// Snapshots all non-reduced canonical messages in
    /// `(compacted_until_seq + 1 ..= end_seq)` along with their `§N§` seqs,
    /// ensuring `end_seq` never splits a `ToolCall`/`ToolCallResult` pair.
    pub fn snapshot_raw_range(
        &self,
        session_id: &str,
        canonical: &[Message],
        target_tail_tokens: Option<usize>,
    ) -> Option<RawSnapshot> {
        let mut guard = self.inner.lock();
        if guard.session_id != session_id {
            let _ = self.bind_session_locked(&mut guard, session_id);
        }
        self.sync_canonical_locked(&mut guard, canonical);

        let min_seq = guard.compacted_until_seq + 1;

        // Collect all candidate paragraphs past `compacted_until_seq`.
        let mut items: Vec<(i64, usize, &Message)> = Vec::new();
        for (idx, msg) in canonical.iter().enumerate() {
            let Some(seq) = guard.canonical_to_seq.get(idx).copied().flatten() else {
                continue;
            };
            if seq >= min_seq {
                items.push((seq, idx, msg));
            }
        }
        if items.is_empty() {
            return None;
        }

        // Determine cut position: either all current raw items (at 65%
        // trigger), or leaving `target_tail_tokens` at the end (e.g. direct
        // jump past 80%).
        let mut cut_len = items.len();
        if let Some(tail_budget) = target_tail_tokens {
            let tokenizer = tiktoken_rs::o200k_base_singleton();
            let mut tail_tokens = 0_usize;
            let mut keep_from = items.len();
            for (pos, (seq, _, msg)) in items.iter().enumerate().rev() {
                if guard.reduced.contains(seq) {
                    continue;
                }
                let t = estimate_message_tokens(tokenizer, msg);
                if tail_tokens + t > tail_budget && keep_from < items.len() {
                    break;
                }
                tail_tokens += t;
                keep_from = pos;
            }
            cut_len = keep_from;
        }

        // Never cut inside a tool-call batch (including parallel tool calls):
        // every ToolCall in `items[..cut_len]` must already have its matching
        // ToolCallResult inside `items[..cut_len]`, and the kept tail must not
        // begin with an orphaned ToolCallResult.
        while cut_len > 0 && !is_tool_boundary_safe(&items, cut_len) {
            cut_len -= 1;
        }

        if cut_len == 0 {
            return None;
        }

        let start_seq = items[0].0;
        let end_seq = items[cut_len - 1].0;

        // Build reduced tool-call pairing so reduced calls also omit their
        // paired results from the Organizer's input slice.
        let reduced_call_ids: HashSet<&str> = items[..cut_len]
            .iter()
            .filter_map(|(seq, _, msg)| match msg {
                Message::ToolCall { call_id, .. } if guard.reduced.contains(seq) => {
                    Some(call_id.as_str())
                }
                _ => None,
            })
            .collect();

        let messages: Vec<(i64, Message)> = items[..cut_len]
            .iter()
            .filter(|(seq, _, msg)| {
                if guard.reduced.contains(seq) {
                    return false;
                }
                if let Message::ToolCallResult { call_id, .. } = msg
                    && reduced_call_ids.contains(call_id.as_str())
                {
                    return false;
                }
                true
            })
            .map(|(seq, _, msg)| (*seq, (*msg).clone()))
            .collect();

        Some(RawSnapshot {
            start_seq,
            end_seq,
            messages,
        })
    }

    /// Commits a generated Compartment (plus extracted `session_facts` and
    /// `memory_stale_signals`) to SQLite, updates the active compartment list,
    /// archives oldest compartments if total tokens exceed the configured
    /// budget (default 40,000), refreshes `<project_memories>`, and bumps the
    /// projection generation.
    pub fn commit_compartment(
        &self,
        compartment: &NewCompartment<'_>,
        facts: &[(String, f64)],
        stale_signals: &[(i64, String)],
    ) -> anyhow::Result<(CompartmentRow, usize)> {
        let saved = self
            .db
            .save_compartment_with_outputs(compartment, facts, stale_signals)?;

        let mut guard = self.inner.lock();
        if guard.session_id == compartment.session_id {
            guard.compartments.push(saved.clone());
            guard.compacted_until_seq = guard.compacted_until_seq.max(saved.end_paragraph);

            // Archive oldest compartments until total active tokens <= budget.
            let budget = self.config.context.compartment_budget_tokens;
            let mut total: usize = guard.compartments.iter().map(|c| c.tokens).sum();
            let mut to_archive = Vec::new();
            while total > budget && guard.compartments.len() > 1 {
                let oldest = guard.compartments.remove(0);
                total = total.saturating_sub(oldest.tokens);
                to_archive.push(oldest.id);
            }
            let archived_compartments = self.db.archive_compartments(&to_archive)?;

            // Refresh `<project_memories>` on compartment swap-in.
            if let Ok(injected) = self
                .recall
                .build_injected_memories(&self.scope_path, Utc::now())
            {
                guard.memory_xml = injected.xml;
            }

            self.bump_generation();
            return Ok((saved, archived_compartments));
        }

        Ok((saved, 0))
    }

    pub fn sync_canonical(&self, session_id: &str, canonical: &[Message]) {
        let mut guard = self.inner.lock();
        if guard.session_id != session_id {
            let _ = self.bind_session_locked(&mut guard, session_id);
        }
        self.sync_canonical_locked(&mut guard, canonical);
    }

    fn sync_canonical_locked(&self, state: &mut ActiveSession, canonical: &[Message]) {
        if canonical.len() < state.canonical_to_seq.len() {
            // Canonical history shrank (e.g. test mutated context directly).
            state.canonical_to_seq.truncate(canonical.len());
        }

        for msg in &canonical[state.canonical_to_seq.len()..] {
            let Some((role, call_id, tool_name, content)) = paragraph_metadata(msg) else {
                state.canonical_to_seq.push(None);
                continue;
            };

            let seq = if state.resumed_cursor < state.resumed_seqs.len() {
                let existing = state.resumed_seqs[state.resumed_cursor];
                state.resumed_cursor += 1;
                existing
            } else {
                let assigned = state.next_seq;
                state.next_seq += 1;
                if let Err(error) = self.db.insert_paragraph(
                    &state.session_id,
                    assigned,
                    role,
                    call_id,
                    tool_name,
                    &content,
                ) {
                    tracing::warn!(
                        event = "magic_context.paragraph.persist_failed",
                        seq = assigned,
                        error = error.to_string(),
                    );
                }
                assigned
            };

            state.canonical_to_seq.push(Some(seq));
        }
    }

    fn bump_generation(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }
}

impl ContextProjector for SessionRuntime {
    fn project(
        &self,
        session_id: &str,
        canonical: &[Message],
        streaming_buf: Option<&str>,
    ) -> Vec<Message> {
        self.project_with_sources(session_id, canonical, streaming_buf).messages
    }

    fn project_with_sources(
        &self,
        session_id: &str,
        canonical: &[Message],
        streaming_buf: Option<&str>,
    ) -> ContextProjection {
        let mut state = self.inner.lock();
        if state.session_id != session_id {
            let _ = self.bind_session_locked(&mut state, session_id);
        }
        self.sync_canonical_locked(&mut state, canonical);

        let mut out = Vec::with_capacity(canonical.len() + state.compartments.len() + 2);

        // 1. Static leading system messages.
        let system_end = canonical
            .iter()
            .take_while(|m| matches!(m, Message::System(_)))
            .count();
        out.extend(canonical[..system_end].iter().cloned());

        // 2. `<project_memories>` block (refreshed only on startup and
        // compartment swap-in so the static system prefix stays cache-hot).
        let memory_start = out.len();
        if !state.memory_xml.is_empty() {
            out.push(Message::System(state.memory_xml.clone()));
        }

        let compartments_start = out.len();

        // 3. Active compartments `[c1][c2]...[ck]`.
        for comp in &state.compartments {
            out.push(Message::User(
                format!(
                    "<compartment_checkpoint seq=\"{}\" paragraphs=\"§{}-{}§\">\n{}\n</compartment_checkpoint>",
                    comp.seq, comp.start_paragraph, comp.end_paragraph, comp.xml
                )
                .into(),
            ));
        }

        let compartments_end = out.len();

        // 4. Active raw tail (`seq > compacted_until_seq`).
        //    Note: `ctx_reduce` ONLY replaces paragraphs inside the Organizer's
        //    input slice (`snapshot_raw_range`), never mutating the live active
        //    context here so KV prompt caching and tool_use/tool_result pairing
        //    remain 100% intact.
        let compacted_until = state.compacted_until_seq;
        let tail_slice = &canonical[system_end..];

        // Index ToolCall call_id -> paragraph seq for `[call §M§ / result §N§]`
        // labeling on tool outputs.
        let mut call_id_to_seq: HashMap<&str, i64> = HashMap::new();
        for (offset, msg) in tail_slice.iter().enumerate() {
            let idx = system_end + offset;
            let Some(seq) = state.canonical_to_seq.get(idx).copied().flatten() else {
                continue;
            };
            if seq <= compacted_until {
                continue;
            }
            if let Message::ToolCall { call_id, .. } = msg {
                call_id_to_seq.insert(call_id.as_str(), seq);
            }
        }

        for (offset, msg) in tail_slice.iter().enumerate() {
            let idx = system_end + offset;
            let seq_opt = state.canonical_to_seq.get(idx).copied().flatten();

            match msg {
                Message::System(_) | Message::Compaction(_) => continue,
                Message::Reasoning(_) => {
                    // Only keep reasoning items belonging to the active tail
                    // (after the last compacted canonical item).
                    let in_tail = state.canonical_to_seq[..idx]
                        .iter()
                        .rev()
                        .flatten()
                        .next()
                        .is_none_or(|&prev_seq| prev_seq >= compacted_until);
                    if in_tail {
                        out.push(msg.clone());
                    }
                    continue;
                }
                _ => {}
            }

            let Some(seq) = seq_opt else {
                continue;
            };
            if seq <= compacted_until {
                continue;
            }

            match msg {
                Message::ToolCall { .. } | Message::Search(_) => {
                    out.push(msg.clone());
                }
                Message::ToolCallResult {
                    call_id,
                    output,
                    summary,
                    images,
                } => {
                    if let Some(&call_seq) = call_id_to_seq.get(call_id.as_str()) {
                        out.push(Message::ToolCallResult {
                            call_id: call_id.clone(),
                            output: format!("[call §{call_seq}§ / result §{seq}§]\n{output}"),
                            summary: summary.clone(),
                            images: images.clone(),
                        });
                    } else {
                        // Defensive guard: if a previously persisted compartment
                        // split a parallel tool-call batch, degrade any orphaned
                        // ToolCallResult into a plain user message so providers
                        // never reject the request for a missing tool_use/call_id.
                        tracing::warn!(
                            event = "magic_context.projector.orphaned_tool_result",
                            seq,
                            call_id = call_id.as_str(),
                        );
                        out.push(Message::User(
                            format!("[§{seq}§ tool output (call compacted)]\n{output}").into(),
                        ));
                    }
                }
                Message::User(input) => {
                    out.push(Message::User(prefix_user_input(input, seq)));
                }
                Message::Assistant(text) => {
                    let prefixed = if text.starts_with(&format!("§{seq}§")) {
                        text.clone()
                    } else {
                        format!("§{seq}§ {text}")
                    };
                    out.push(Message::Assistant(prefixed));
                }
                Message::System(_) | Message::Reasoning(_) | Message::Compaction(_) => {}
            }
        }

        if let Some(buf) = streaming_buf
            && !buf.trim().is_empty()
        {
            out.push(Message::Assistant(buf.to_owned()));
        }

        ContextProjection {
            messages: out,
            memory: memory_start..compartments_start,
            compartments: compartments_start..compartments_end,
        }
    }

    fn fork_session(
        &self,
        source_id: &str,
        fork_id: &str,
        canonical: &[Message],
    ) -> anyhow::Result<()> {
        let mut state = self.inner.lock();
        if state.session_id != source_id {
            self.bind_session_locked(&mut state, source_id)?;
        }
        // Pick up any messages appended since the last context projection.
        self.sync_canonical_locked(&mut state, canonical);
        let paragraph_count = state.canonical_to_seq.iter().flatten().count();
        self.db
            .fork_session(source_id, fork_id, &self.scope_path, paragraph_count)
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
}

fn paragraph_metadata(msg: &Message) -> Option<(&'static str, Option<&str>, Option<&str>, String)> {
    match msg {
        Message::User(input) => Some(("user", None, None, input.display())),
        Message::Assistant(text) => Some(("assistant", None, None, text.clone())),
        Message::ToolCall {
            call_id,
            name,
            arguments,
        } => Some((
            "tool_call",
            Some(call_id.as_str()),
            Some(name.as_str()),
            arguments.clone(),
        )),
        Message::ToolCallResult {
            call_id, output, ..
        } => Some(("tool_result", Some(call_id.as_str()), None, output.clone())),
        Message::Search(search) => Some((
            "search",
            Some(search.id()),
            None,
            format!("{:?}", search.action()),
        )),
        Message::System(_) | Message::Reasoning(_) | Message::Compaction(_) => None,
    }
}

fn prefix_user_input(input: &UserInput, seq: i64) -> UserInput {
    let prefix = format!("§{seq}§ ");
    let mut parts = input.parts().to_vec();
    match parts.first_mut() {
        Some(InputPart::Text(first)) => {
            if !first.starts_with(&format!("§{seq}§")) {
                *first = format!("{prefix}{first}");
            }
        }
        _ => {
            parts.insert(0, InputPart::Text(prefix));
        }
    }
    UserInput::new(parts)
}

/// Returns true iff cutting `items` at `cut_len` keeps every `ToolCall` paired
/// with its `ToolCallResult` on the same side of the cut.
fn is_tool_boundary_safe(items: &[(i64, usize, &Message)], cut_len: usize) -> bool {
    if items
        .get(cut_len)
        .is_some_and(|(_, _, msg)| matches!(msg, Message::ToolCallResult { .. }))
    {
        return false;
    }

    let mut open_calls: HashSet<&str> = HashSet::new();
    for (_, _, msg) in &items[..cut_len] {
        match msg {
            Message::ToolCall { call_id, .. } => {
                open_calls.insert(call_id.as_str());
            }
            Message::ToolCallResult { call_id, .. } => {
                open_calls.remove(call_id.as_str());
            }
            _ => {}
        }
    }
    open_calls.is_empty()
}

fn estimate_message_tokens(tokenizer: &tiktoken_rs::CoreBPE, msg: &Message) -> usize {
    match msg {
        Message::System(t) | Message::Assistant(t) => tokenizer.count_ordinary(t) + 4,
        Message::User(u) => {
            let text_t = tokenizer.count_ordinary(&u.text());
            let img_t: usize = u.images().map(|i| i.estimated_tokens()).sum();
            text_t + img_t + 4
        }
        Message::ToolCall {
            name, arguments, ..
        } => tokenizer.count_ordinary(name) + tokenizer.count_ordinary(arguments) + 8,
        Message::ToolCallResult { output, images, .. } => {
            let image_tokens: usize = images.iter().map(|img| img.estimated_tokens()).sum();
            tokenizer.count_ordinary(output) + image_tokens + 8
        }
        Message::Search(s) => tokenizer.count_ordinary(&format!("{:?}", s.action())) + 8,
        Message::Reasoning(bytes) => bytes.len() / 4,
        Message::Compaction(c) => c.state().len() / 4,
    }
}

/// Convenience wrapper type for publishing [`SessionRuntime`] as a chorda
/// service.
#[derive(Clone)]
pub struct SessionRuntimeService(pub Arc<SessionRuntime>);

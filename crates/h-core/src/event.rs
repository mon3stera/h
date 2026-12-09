use serde::Serialize;

use crate::{
    command::Command,
    context::{Search, SearchView},
    input::UserInput,
    tool::{Presentation, ToolCall, ToolCallResult},
};

#[derive(Debug)]
pub enum AgentCommand {
    Prompt(UserInput),
    /// One tool-free answer from a snapshot, routed only to its read-only view.
    Btw {
        question: String,
        updates: tokio::sync::mpsc::Sender<AgentViewEvent>,
    },
    /// Background plugin notification (e.g. subagent completion or failure)
    /// that wakes an idle agent without echoing a user prompt in the UI.
    /// Bound to its originating session so queued notifications do not cross
    /// session switches.
    SystemWakeup {
        session_id: String,
        text: String,
    },
    Run(Command),
    Cancel,
    /// Replays the whole conversation onto the view bus, so a frontend that
    /// missed part of the stream (a reconnected IDE webview) can rebuild its
    /// transcript without restarting the session.
    Rebroadcast,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentRunState {
    Running,
    Idle,
    Completed,
    Error,
    Cancelled,
}

/// Snapshot of one active or recently settled subagent for UI status bars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubagentView {
    pub id: String,
    pub name: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_effort: Option<String>,
    pub state: SubagentRunState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Local token estimates for disjoint parts of the active provider context.
/// These are not the provider's usage numbers or the size of the session archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ContextBreakdown {
    pub system_prompt: usize,
    pub memory: usize,
    pub compartments: usize,
    pub provider_compaction: usize,
    pub conversation: usize,
    pub tool_history: usize,
    pub tools_and_framing: usize,
}

#[derive(Debug, Clone, Copy)]
pub enum CompletedReason {
    Final,
    NeedCall,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum AgentViewEvent {
    Startup {
        model: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        thinking_effort: Option<String>,
    },
    /// A prompt the user already submitted. The live path never needs this — the
    /// UI echoes what was typed as it is committed — but replaying an archived
    /// session has no other way to put the user's own turns back on screen.
    Prompt(String),
    TextDelta(String),
    Search(SearchView),
    Tool(Presentation),
    TurnStart,
    /// Both values are local estimates. `context` is the next request size,
    /// while `turn` accumulates estimated request and response tokens.
    TokenUsage {
        #[serde(skip_serializing_if = "Option::is_none")]
        context: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        turn: Option<usize>,
    },
    /// Estimated category counts; `None` means the estimator is unavailable.
    ContextBreakdown(Option<ContextBreakdown>),
    /// Session-wide token accounting summed over every provider-reported
    /// request, broadcast each time a request settles. Lets the UI show the
    /// session's cache hit rate and total spend.
    SessionUsage {
        input_tokens: usize,
        output_tokens: usize,
        cached_tokens: usize,
        cache_write_tokens: usize,
    },
    /// The previous context was archived and replaced by a fresh session.
    SessionStarted,
    /// Switched to a new branch that inherits the transcript, but not the
    /// parent's usage counters or running background tasks.
    SessionForked {
        parent_id: String,
        session_id: String,
    },
    /// A slash command finished, whether successfully or with an error already
    /// reported through [`Self::Err`].
    CommandFinished(Command),
    /// Full snapshot of currently tracked subagents for the UI footer.
    Subagents(Vec<SubagentView>),
    /// Context compaction completed and replaced the previous context window.
    ContextCompacted,
    /// Informational status notice rendered inline in the transcript (for
    /// example background compartment lifecycle updates).
    Notice(String),
    /// `completed` is true when the turn ended because the model finished
    /// speaking, rather than because it failed part way through. `error`
    /// carries the terminal failure message when the turn ended with an error.
    TurnFinished {
        completed: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Completed,
    #[serde(rename = "error")]
    Err(String),
}

/// Token usage the provider reported for one completed request. The input
/// count is the whole context that request carried, so `input_tokens +
/// output_tokens` is the authoritative context size at the moment the
/// response finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: usize,
    pub output_tokens: usize,
    /// Input tokens served from the prompt cache (reads), when reported.
    /// OpenAI reports these for every request; Anthropic only when caching is
    /// in play.
    pub cached_tokens: Option<usize>,
    /// Input tokens written to the prompt cache, when reported. GPT-5.6 and
    /// later bill these at a premium, so they matter for cost.
    pub cache_write_tokens: Option<usize>,
}

#[derive(Debug, Clone)]
pub enum ModelSignal {
    TextDelta(String),
    Reasoning(Vec<u8>),
    Search(Search),
    ToolCallStarted(ToolCall),
    ToolCallCompleted(ToolCallResult),
    Completed {
        reason: CompletedReason,
        /// The exact usage of the finished request, when the provider reports
        /// one. Absent means the local estimator stays in charge.
        usage: Option<Usage>,
    },
    Unsupported,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        context::{SearchAction, SearchStatus, SearchView},
        tool::{DisplayBlock, Presentation, ToolCallId, ToolCallStatus},
    };

    fn to_json(event: &AgentViewEvent) -> serde_json::Value {
        serde_json::to_value(event).expect("view events must serialize")
    }

    #[test]
    fn view_events_serialize_with_a_type_tag() {
        assert_eq!(
            to_json(&AgentViewEvent::TextDelta("hi".to_owned())),
            json!({"type": "text_delta", "data": "hi"})
        );
        assert_eq!(
            to_json(&AgentViewEvent::TurnFinished {
                completed: true,
                error: None,
            }),
            json!({"type": "turn_finished", "data": {"completed": true}})
        );
        assert_eq!(
            to_json(&AgentViewEvent::TurnFinished {
                completed: false,
                error: Some("provider failed".to_owned()),
            }),
            json!({"type": "turn_finished", "data": {"completed": false, "error": "provider failed"}})
        );
        assert_eq!(
            to_json(&AgentViewEvent::TokenUsage {
                context: Some(12),
                turn: None,
            }),
            json!({"type": "token_usage", "data": {"context": 12}})
        );
        assert_eq!(
            to_json(&AgentViewEvent::CommandFinished(Command::Compact)),
            json!({"type": "command_finished", "data": "/compact"})
        );
        assert_eq!(
            to_json(&AgentViewEvent::Err("oops".to_owned())),
            json!({"type": "error", "data": "oops"})
        );
    }

    #[test]
    fn search_events_carry_only_the_renderable_projection() {
        let search = SearchView::new(
            "ws-1",
            SearchStatus::Succeeded,
            Some(SearchAction::Query {
                query: "Rust async runtimes".to_owned(),
                sources: Vec::new(),
            }),
        );

        assert_eq!(
            to_json(&AgentViewEvent::Search(search)),
            json!({
                "type": "search",
                "data": {
                    "id": "ws-1",
                    "status": "Succeeded",
                    "action": { "Query": { "query": "Rust async runtimes" } },
                }
            })
        );
    }

    #[test]
    fn tool_events_carry_the_presentation_tree() {
        let presentation = Presentation {
            call_id: ToolCallId("call-1".to_owned()),
            name: "bash".to_owned(),
            label: "Run bash".to_owned(),
            target: Some("echo hi".to_owned()),
            status: ToolCallStatus::Failed {
                message: "exit 1".to_owned(),
            },
            blocks: vec![DisplayBlock::Summary("done".to_owned())],
            detail_blocks: Vec::new(),
        };

        assert_eq!(
            to_json(&AgentViewEvent::Tool(presentation)),
            json!({
                "type": "tool",
                "data": {
                    "call_id": "call-1",
                    "name": "bash",
                    "label": "Run bash",
                    "target": "echo hi",
                    "status": { "type": "failed", "data": { "message": "exit 1" } },
                    "blocks": [{ "type": "summary", "data": "done" }],
                }
            })
        );
    }
}

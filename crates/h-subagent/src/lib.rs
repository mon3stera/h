//! Depth-1 asynchronous subagent system as a chorda plugin.
//!
//! Main agents can spawn isolated child agents with an explicit tool allowlist
//! (automatically stripping non-delegatable tools such as `ask`, `subagent_*`,
//! and `tool_expand`), inspect live status, wait with immediate error
//! surfacing, send follow-up messages, and kill subagents. Live snapshots are
//! broadcast via [`h_core::event::AgentViewEvent::Subagents`] for the TUI
//! footer.

pub mod manager;
pub mod plugin;
pub mod tools;

#[cfg(test)]
mod tests;

pub use manager::{
    DEFAULT_SUBAGENT_TOOLS, SubagentManager, SubagentManagerService, SubagentSnapshot, WaitMode,
    WaitOutcome,
};
pub use plugin::{SUBAGENT_POLICY_PROMPT, SubagentPlugin};

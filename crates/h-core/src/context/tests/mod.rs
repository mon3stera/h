//! Tests for the conversation context, grouped by topic. Shared fixtures
//! live here.

mod archive;
mod projection;
mod session;
mod workspace;

use std::{fs as std_fs, path::Path, process::Command};

use serde_json::{Value, json};

use super::*;
use crate::{
    model::Protocol,
    tool::{FetchTool, FileBufferStore, GrepTool, ReadFileTool, Summary, WriteFileTool},
};

fn exploratory_tools() -> ToolRegistry {
    let buffers = FileBufferStore::default();
    let mut tools = ToolRegistry::new();

    tools
        .register(ReadFileTool::new(buffers.clone()))
        .register(GrepTool)
        .register(FetchTool::new().unwrap())
        .register(WriteFileTool::new(buffers));

    tools
}

fn tool_call(id: &str, name: &str) -> Message {
    Message::ToolCall {
        call_id: id.to_owned(),
        name: name.to_owned(),
        arguments: "{}".to_owned(),
    }
}

fn tool_result(id: &str, summary: Summary) -> Message {
    Message::ToolCallResult {
        call_id: id.to_owned(),
        output: "{}".to_owned(),
        summary: Some(summary),
        images: Vec::new(),
    }
}

fn read_summary(path: &str, lines: usize) -> Summary {
    Summary::new(1, json!({"path": path, "lines": lines}))
}

fn compacted_output(name: &str, detail: &str) -> String {
    format!(
        "<tool-summary>Older tool output truncated. Tool {name:?} succeeded. {detail}</tool-summary>"
    )
}

fn compaction(id: &str) -> Compaction {
    Compaction::new(
        serde_json::to_vec(&json!([{
            "type": "compaction",
            "id": id,
            "encrypted_content": "opaque",
        }]))
        .unwrap(),
        None,
    )
}

fn context_with_prompt(id: &str, prompt: &str) -> Context {
    Context {
        id: id.to_owned(),
        forked_from: None,
        buf: String::new(),
        histories: vec![Message::User(prompt.into())],
        token_count: None,
        tool_compaction: ToolCompaction::default(),
        session_totals: SessionTotals::default(),
        identity: None,
    }
}

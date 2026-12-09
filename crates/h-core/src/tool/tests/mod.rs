//! Tests for the tool system, grouped by tool and area. Shared helpers live
//! here so every topic module can reach them through `use super::*`.

use std::path::PathBuf;

use super::*;

mod ask;
mod bash;
mod edit;
mod fetch;
mod grep;
mod presentation;
mod read;
mod registry;
mod write;

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: ToolCallId("call-1".to_owned()),
        name: name.to_owned(),
        arguments,
    }
}

fn temporary_file(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("h-{name}-{}", uuid::Uuid::new_v4()))
}

fn diff_of(presentation: &Presentation) -> Vec<DiffLine> {
    let DisplayBlock::Diff { lines } = &presentation.detail_blocks[0] else {
        panic!("expected a diff block in detail_blocks");
    };

    lines.clone()
}

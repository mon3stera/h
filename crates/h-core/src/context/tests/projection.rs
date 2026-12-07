//! The provider-facing projection: compaction boundaries and frozen tool
//! outputs.

use super::*;

#[test]
fn provider_projection_uses_the_latest_compaction_boundary() {
    let mut context = Context::new();
    *context.histories_mut() = vec![
        Message::System("instructions".to_owned()),
        Message::User("old prompt".into()),
        Message::Compaction(compaction("cmp-1")),
        Message::Assistant("after first compaction".to_owned()),
        Message::Compaction(compaction("cmp-2")),
        Message::User("new prompt".into()),
    ];

    assert!(matches!(
        context.provider_messages().as_slice(),
        [
            Message::System(system),
            Message::Compaction(compaction),
            Message::User(prompt),
        ] if system == "instructions"
            && serde_json::from_slice::<Value>(compaction.state()).unwrap()[0]["id"] == "cmp-2"
            && prompt.text() == "new prompt"
    ));
}

#[test]
fn compact_input_removes_only_the_leading_system_prefix() {
    let mut context = Context::new();
    *context.histories_mut() = vec![
        Message::System("global prompts".to_owned()),
        Message::System("workspace info".to_owned()),
        Message::User("inspect the project".into()),
        Message::System("later system data".to_owned()),
    ];

    assert!(matches!(
        context.compaction_input().as_slice(),
        [Message::User(prompt), Message::System(later)]
            if prompt.text() == "inspect the project" && later == "later system data"
    ));
}

#[test]
fn provider_projection_preserves_reasoning_and_each_tool_call_shell() {
    let tools = exploratory_tools();
    let mut context = Context::new();
    let reasoning =
        br#"{"type":"reasoning","id":"rs-1","summary":[],"encrypted_content":"opaque"}"#.to_vec();

    *context.histories_mut() = vec![
        Message::User("inspect the project".into()),
        Message::Reasoning(reasoning.clone()),
        tool_call("read-1", "read_file"),
        tool_result("read-1", read_summary("a.rs", 10)),
        tool_call("grep-1", "grep"),
        tool_result(
            "grep-1",
            Summary::new(
                1,
                json!({
                    "path": "src",
                    "pattern": "parse",
                    "returned_lines": 2,
                }),
            ),
        ),
        tool_call("fetch-1", "fetch"),
        tool_result(
            "fetch-1",
            Summary::new(
                1,
                json!({
                    "url": "https://example.com/docs",
                    "lines": 20,
                }),
            ),
        ),
        tool_call("read-2", "read_file"),
        tool_result("read-2", read_summary("b.rs", 5)),
        Message::Assistant("done".to_owned()),
    ];
    let raw_len = context.histories().len();

    context.complete_turn(NonZeroUsize::new(1).unwrap(), &tools);

    assert_eq!(
        context.histories().len(),
        raw_len,
        "raw replay stays intact"
    );
    assert!(matches!(
        context.provider_messages().as_slice(),
        [
            Message::User(prompt),
            Message::Reasoning(projected_reasoning),
            Message::ToolCall { call_id: read_1_call, name: read_1_name, .. },
            Message::ToolCallResult { call_id: read_1_result, output: read_1_output, .. },
            Message::ToolCall { call_id: grep_call, name: grep_name, .. },
            Message::ToolCallResult { call_id: grep_result, output: grep_output, .. },
            Message::ToolCall { call_id: fetch_call, name: fetch_name, .. },
            Message::ToolCallResult { call_id: fetch_result, output: fetch_output, .. },
            Message::ToolCall { call_id: read_2_call, name: read_2_name, .. },
            Message::ToolCallResult { call_id: read_2_result, output: read_2_output, .. },
            Message::Assistant(answer),
        ] if prompt.text() == "inspect the project"
            && projected_reasoning == &reasoning
            && read_1_call == "read-1"
            && read_1_result == read_1_call
            && read_1_name == "read_file"
            && read_1_output == &compacted_output("read_file", "Read 10 lines from \"a.rs\".")
            && grep_call == "grep-1"
            && grep_result == grep_call
            && grep_name == "grep"
            && grep_output == &compacted_output("grep", "Matched 2 lines in \"src\" for pattern \"parse\".")
            && fetch_call == "fetch-1"
            && fetch_result == fetch_call
            && fetch_name == "fetch"
            && fetch_output == &compacted_output("fetch", "Fetched 20 lines from \"https://example.com/docs\".")
            && read_2_call == "read-2"
            && read_2_result == read_2_call
            && read_2_name == "read_file"
            && read_2_output == &compacted_output("read_file", "Read 5 lines from \"b.rs\".")
            && answer == "done"
    ));
}

#[test]
fn a_tool_without_compaction_keeps_its_original_result() {
    let tools = exploratory_tools();
    let mut context = Context::new();
    *context.histories_mut() = vec![
        tool_call("read-1", "read_file"),
        tool_result("read-1", read_summary("a.rs", 10)),
        tool_call("write-1", "write_file"),
        tool_result("write-1", Summary::new(1, json!({"path": "a.rs"}))),
        tool_call("read-2", "read_file"),
        tool_result("read-2", read_summary("b.rs", 5)),
    ];

    context.complete_turn(NonZeroUsize::new(1).unwrap(), &tools);

    let messages = context.provider_messages();
    assert!(matches!(
        messages.as_slice(),
        [
            Message::ToolCall { call_id: first_call, .. },
            Message::ToolCallResult { call_id: first_result, output: first_output, .. },
            Message::ToolCall { call_id: write_call, name, .. },
            Message::ToolCallResult { call_id: write_result, output: write_output, .. },
            Message::ToolCall { call_id: second_call, .. },
            Message::ToolCallResult { call_id: second_result, output: second_output, .. },
        ] if first_call == "read-1"
            && first_result == first_call
            && first_output == &compacted_output("read_file", "Read 10 lines from \"a.rs\".")
            && write_call == "write-1"
            && write_result == write_call
            && name == "write_file"
            && write_output == "{}"
            && second_call == "read-2"
            && second_result == second_call
            && second_output == &compacted_output("read_file", "Read 5 lines from \"b.rs\".")
    ));
}

#[test]
fn an_incompatible_summary_stays_in_raw_history() {
    let tools = exploratory_tools();
    let mut context = Context::new();
    *context.histories_mut() = vec![
        tool_call("read-1", "read_file"),
        tool_result("read-1", read_summary("a.rs", 10)),
        tool_call("read-old", "read_file"),
        tool_result(
            "read-old",
            Summary::new(2, json!({"path": "old.rs", "lines": 7})),
        ),
        tool_call("read-2", "read_file"),
        tool_result("read-2", read_summary("b.rs", 5)),
    ];

    context.complete_turn(NonZeroUsize::new(1).unwrap(), &tools);

    assert!(matches!(
        context.provider_messages().as_slice(),
        [
            Message::ToolCall { call_id: first_call, .. },
            Message::ToolCallResult { call_id: first_result, output: first_output, .. },
            Message::ToolCall { call_id: old_call, .. },
            Message::ToolCallResult { call_id: old_result, output: old_output, .. },
            Message::ToolCall { call_id: second_call, .. },
            Message::ToolCallResult { call_id: second_result, output: second_output, .. },
        ] if first_call == "read-1"
            && first_result == first_call
            && first_output == &compacted_output("read_file", "Read 10 lines from \"a.rs\".")
            && old_call == "read-old"
            && old_result == old_call
            && old_output == "{}"
            && second_call == "read-2"
            && second_result == second_call
            && second_output == &compacted_output("read_file", "Read 5 lines from \"b.rs\".")
    ));
}

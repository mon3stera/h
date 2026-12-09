//! The streaming buffer, recorded prompts, and session lifecycle.

use super::*;

#[test]
fn an_empty_stream_buffer_records_no_message() {
    let mut context = Context::new();

    context.prepare_buf();
    context.finalize_buf(Message::Assistant);

    assert!(
        context.histories().is_empty(),
        "a boundary with no text is not a turn"
    );
}

#[test]
fn a_whitespace_only_buffer_records_no_message() {
    let mut context = Context::new();

    context.append_buf("  \n\t ");
    context.finalize_buf(Message::Assistant);

    assert!(context.histories().is_empty());
}

#[test]
fn a_buffer_with_text_is_recorded_whole() {
    let mut context = Context::new();

    context.append_buf("  indented\n");
    context.finalize_buf(Message::Assistant);

    assert!(
        matches!(
            context.histories(),
            [Message::Assistant(text)] if text == "  indented\n"
        ),
        "surrounding whitespace decides nothing but is not stripped"
    );
}

#[test]
fn finalizing_twice_does_not_repeat_the_message() {
    let mut context = Context::new();

    context.append_buf("said once");
    context.finalize_buf(Message::Assistant);
    context.finalize_buf(Message::Assistant);

    assert_eq!(context.histories().len(), 1);
}

#[test]
fn prompts_are_reported_in_the_order_they_were_asked() {
    let context = Context {
        id: "session-1".to_owned(),
        forked_from: None,
        buf: String::new(),
        histories: vec![
            Message::System("workspace info".to_owned()),
            Message::User("first".into()),
            Message::Assistant("answer".to_owned()),
            Message::ToolCall {
                call_id: "call-1".to_owned(),
                name: "bash".to_owned(),
                arguments: "{}".to_owned(),
            },
            Message::User("second".into()),
        ],
        token_count: None,
        tool_compaction: ToolCompaction::default(),
        session_totals: SessionTotals::default(),
        identity: None,
    };

    assert_eq!(context.prompts(), ["first", "second"]);
}

#[test]
fn a_context_holding_only_system_messages_has_no_exchange() {
    let context = Context {
        id: "session-1".to_owned(),
        forked_from: None,
        buf: String::new(),
        histories: vec![
            Message::System("global prompts".to_owned()),
            Message::System("workspace info".to_owned()),
        ],
        token_count: None,
        tool_compaction: ToolCompaction::default(),
        session_totals: SessionTotals::default(),
        identity: None,
    };

    assert!(!context.has_exchange());
}

#[test]
fn a_skill_catalog_is_its_own_system_message() {
    let mut context = Context::new();
    context
        .histories_mut()
        .push(Message::System("global prompts".to_owned()));

    context.inject_skill_catalog("<available_skills />".to_owned());

    assert!(matches!(
        context.histories(),
        [Message::System(global), Message::System(skills)]
            if global == "global prompts" && skills == "<available_skills />"
    ));
}

#[test]
fn one_user_message_is_enough_of_an_exchange_to_keep() {
    let mut context = context_with_prompt("session-1", "teach me borrow checking");
    context
        .histories_mut()
        .insert(0, Message::System("global prompts".to_owned()));

    assert!(context.has_exchange());
}

#[test]
fn starting_a_session_keeps_only_system_messages() {
    let mut context = Context {
        id: "old-session".to_owned(),
        forked_from: None,
        buf: "partial response".to_owned(),
        histories: vec![
            Message::System("global prompts".to_owned()),
            Message::User("old question".into()),
            Message::Assistant("old answer".to_owned()),
            Message::System("workspace info".to_owned()),
        ],
        token_count: Some(2_400),
        tool_compaction: ToolCompaction {
            completed_turns: 3,
            ..ToolCompaction::default()
        },
        session_totals: SessionTotals {
            input_tokens: 50,
            ..SessionTotals::default()
        },
        identity: None,
    };

    context.start_session();

    assert_ne!(context.id, "old-session");
    assert!(context.buf.is_empty());
    assert_eq!(context.token_count, None);
    assert_eq!(context.tool_compaction.completed_turns, 0);
    assert_eq!(context.session_totals, SessionTotals::default());
    assert!(matches!(
        context.histories.as_slice(),
        [Message::System(global), Message::System(workspace)]
            if global == "global prompts" && workspace == "workspace info"
    ));
}

#[test]
fn start_session_keeps_the_upstream_identity() {
    let mut context = context_with_prompt("session-1", "teach me borrow checking");
    context.set_identity(Some(Identity {
        protocol: Protocol::OpenAI,
        base_url: "https://api.openai.com/v1".to_owned(),
    }));
    context.inject_system_prompt("system prompt".to_owned());
    context.start_session();

    assert_eq!(
        context.identity(),
        Some(&Identity {
            protocol: Protocol::OpenAI,
            base_url: "https://api.openai.com/v1".to_owned(),
        })
    );
    assert_eq!(context.prompts(), Vec::<String>::new());
}

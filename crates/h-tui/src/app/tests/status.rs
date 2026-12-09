//! The turn spinner and the status line.

use ratatui::{style::Color, text::Span};

const FIRST_LABEL: &str = "h-ing...";

use super::*;

#[test]
fn the_spinner_only_takes_a_row_while_a_turn_runs() {
    let (mut app, mut terminal) = app_with_size(40, 8);

    let idle = drawn(&mut app, &mut terminal);
    assert!(!idle.iter().any(|row| row.contains("h-")), "{idle:?}");

    app.state.turn_in_progress = true;
    let busy = drawn(&mut app, &mut terminal);

    assert!(busy.iter().any(|row| row.contains("h-ing...")), "{busy:?}");
    assert!(
        busy.iter().any(|row| row.contains("Esc to cancel")),
        "{busy:?}"
    );
}

#[test]
fn the_spinner_is_flanked_by_gaps() {
    let (mut app, mut terminal) = app_with_size(40, 8);
    app.state.turn_in_progress = true;

    let rows = drawn(&mut app, &mut terminal);
    let spinner = rows
        .iter()
        .position(|row| row.contains("h-ing..."))
        .expect("the spinner should be visible");

    assert!(
        rows[spinner - 1].is_empty(),
        "a gap should separate the display above: {rows:?}"
    );
    assert!(
        rows[spinner + 1].is_empty(),
        "a gap should separate the input below: {rows:?}"
    );
    assert!(rows[spinner + 2].contains('─'), "{rows:?}");
}

/// The word spans of the spinner line, skipping the leading glyph.
fn spinner_word(app: &App) -> Vec<Span<'static>> {
    app.spinner_line().spans[1..1 + FIRST_LABEL.len()].to_vec()
}

#[test]
fn the_chase_starts_with_the_whole_word_plain() {
    let (mut app, _) = app_with_size(40, 8);
    app.state.turn_in_progress = true;

    let word = spinner_word(&app);

    assert_eq!(word.len(), FIRST_LABEL.len());
    assert!(
        word.iter().all(|span| span.style.fg.is_none()),
        "the rest frame shows no gray: {word:?}"
    );
}

#[test]
fn a_four_character_band_slides_through_the_word() {
    let (mut app, _) = app_with_size(40, 8);

    fn gray_positions(word: &[Span<'static>]) -> Vec<usize> {
        word.iter()
            .enumerate()
            .filter_map(|(index, span)| (span.style.fg == Some(Color::DarkGray)).then_some(index))
            .collect()
    }

    for start in 0..=FIRST_LABEL.len() - 4 {
        app.advance_spinner();
        assert_eq!(
            gray_positions(&spinner_word(&app)),
            (start..start + 4).collect::<Vec<_>>()
        );
    }
    app.advance_spinner();
    assert!(gray_positions(&spinner_word(&app)).is_empty());
}

#[test]
fn thinking_labels_vary_between_turns_but_not_between_frames() {
    let (mut app, mut terminal) = app_with_size(60, 12);
    app.handle_agent_event(AgentViewEvent::TurnStart);
    assert!(
        drawn(&mut app, &mut terminal)
            .iter()
            .any(|row| row.contains("h-ing..."))
    );
    app.handle_agent_event(AgentViewEvent::TurnFinished {
        completed: true,
        error: None,
    });
    app.handle_agent_event(AgentViewEvent::TurnStart);
    for _ in 0..12 {
        assert!(
            drawn(&mut app, &mut terminal)
                .iter()
                .any(|row| row.contains("Thinking..."))
        );
        app.advance_spinner();
    }
}

#[test]
fn spinner_describes_active_tools_and_returns_to_thinking() {
    use h_core::tool::{Presentation, ToolCallId, ToolCallStatus};

    let (mut app, mut terminal) = app_with_size(60, 12);
    app.handle_agent_event(AgentViewEvent::TurnStart);
    for (name, expected) in [
        ("ReadFile", "Exploring..."),
        ("Edit", "Editing..."),
        ("Write", "Editing..."),
        ("Bash", "Running..."),
    ] {
        let mut tool = Presentation {
            call_id: ToolCallId(name.into()),
            name: name.into(),
            label: name.into(),
            target: None,
            status: ToolCallStatus::Running,
            blocks: vec![],
            detail_blocks: vec![],
        };
        app.handle_agent_event(AgentViewEvent::Tool(tool.clone()));
        assert!(
            drawn(&mut app, &mut terminal)
                .iter()
                .any(|row| row.contains(expected))
        );
        tool.status = ToolCallStatus::Succeeded;
        app.handle_agent_event(AgentViewEvent::Tool(tool));
        let rows = drawn(&mut app, &mut terminal);
        assert!(!rows.iter().any(|row| row.contains(expected)));
        assert!(rows.iter().any(|row| row.contains("h-ing...")));
    }
}

#[test]
fn the_elapsed_time_sits_in_the_same_column_whatever_the_frame() {
    let (mut app, mut terminal) = app_with_size(40, 8);
    app.state.turn_in_progress = true;
    app.handle_agent_event(AgentViewEvent::TurnStart);

    let column = |app: &mut App, terminal: &mut Terminal<TestBackend>| {
        drawn(app, terminal)
            .into_iter()
            .find(|row| row.contains("(0s)"))
            .and_then(|row| row.find("(0s)"))
    };

    let first = column(&mut app, &mut terminal);
    app.advance_spinner();
    app.advance_spinner();
    let later = column(&mut app, &mut terminal);

    assert!(first.is_some(), "the counter should be drawn");
    assert_eq!(first, later, "it must not shuffle as the animation cycles");
}

#[test]
fn the_spinner_shows_accumulated_turn_tokens_after_elapsed_time() {
    let (mut app, mut terminal) = app_with_size(40, 8);

    app.handle_agent_event(AgentViewEvent::TurnStart);
    app.handle_agent_event(AgentViewEvent::TokenUsage {
        context: Some(2_400),
        turn: Some(5_500),
    });

    assert!(
        drawn(&mut app, &mut terminal)
            .iter()
            .any(|row| row.contains("(0s ↓ 5.5K)"))
    );
}

#[test]
fn the_counter_appears_only_once_a_turn_is_running() {
    let (mut app, mut terminal) = app_with_size(40, 8);
    app.state.turn_in_progress = true;

    assert!(
        !drawn(&mut app, &mut terminal)
            .iter()
            .any(|row| row.contains("(0s")),
        "no turn has started, so there is nothing to count"
    );

    app.handle_agent_event(AgentViewEvent::TurnStart);

    assert!(
        drawn(&mut app, &mut terminal)
            .iter()
            .any(|row| row.contains("(0s)"))
    );
}

#[test]
fn context_usage_sits_below_the_input_and_uses_the_configured_limit() {
    let (mut app, mut terminal) = app_with_size(80, 8);

    app.handle_agent_event(AgentViewEvent::TokenUsage {
        context: Some(2_400),
        turn: None,
    });

    let rows = drawn(&mut app, &mut terminal);

    assert!(
        rows.last().is_some_and(|row| {
            row.ends_with("context 2.4K/200K ([██████████] 98.8% left)")
        }),
        "the status belongs on the bottom row: {rows:?}"
    );
}

#[test]
fn the_status_line_shows_the_session_cache_statistic_on_the_right() {
    let (mut app, mut terminal) = app_with_size(100, 8);

    app.handle_agent_event(AgentViewEvent::SessionUsage {
        input_tokens: 100_000,
        output_tokens: 2_000,
        cached_tokens: 87_000,
        cache_write_tokens: 1_200,
    });

    let rows = drawn(&mut app, &mut terminal);

    assert!(
        rows.last().is_some_and(|row| {
            row.contains("cache 87%") && row.contains("100K in") && row.contains("2K out")
        }),
        "the cache statistic belongs on the bottom row: {rows:?}"
    );
    assert!(
        rows.last().is_some_and(|row| row.contains("1.2K written")),
        "cache writes are shown when the provider reports them: {rows:?}"
    );

    // A session with no reported usage hides the segment entirely.
    let (mut app, mut terminal) = app_with_size(100, 8);
    let rows = drawn(&mut app, &mut terminal);

    assert!(
        !rows.last().is_some_and(|row| row.contains("cache")),
        "no usage means no cache statistic: {rows:?}"
    );
}

#[test]
fn the_cache_hit_rate_keeps_hundredths_when_fractional() {
    let (mut app, mut terminal) = app_with_size(100, 8);

    app.handle_agent_event(AgentViewEvent::SessionUsage {
        input_tokens: 100_000,
        output_tokens: 2_000,
        cached_tokens: 99_150,
        cache_write_tokens: 0,
    });

    let rows = drawn(&mut app, &mut terminal);

    assert!(
        rows.last().is_some_and(|row| row.contains("cache 99.15%")),
        "a fractional hit rate keeps both decimals: {rows:?}"
    );
    assert!(
        rows.last().is_some_and(|row| !row.contains("cache 99.1%")),
        "a two-digit fraction is not truncated to one decimal: {rows:?}"
    );
}

#[test]
fn the_status_line_names_the_model_and_effort_on_the_left() {
    let (mut app, mut terminal) = app_with_size(80, 8);

    app.handle_agent_event(AgentViewEvent::Startup {
        model: "gpt-5.6-sol".to_owned(),
        thinking_effort: Some("medium".to_owned()),
    });

    let rows = drawn(&mut app, &mut terminal);

    assert!(
        rows.last()
            .is_some_and(|row| row.starts_with("gpt-5.6-sol · medium")),
        "the model belongs on the bottom row: {rows:?}"
    );
}

#[test]
fn the_model_alone_has_no_dangling_separator() {
    let mut app = App::default();

    app.handle_agent_event(AgentViewEvent::Startup {
        model: "claude".to_owned(),
        thinking_effort: None,
    });

    let text = app
        .model_line()
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();

    assert_eq!(text, "claude");
}

#[test]
fn context_percentage_uses_rainbow_spans() {
    let mut app = App {
        context_window: 100_000,
        ..App::default()
    };
    app.state.context_tokens = Some(45_000);

    let line = app.context_line();
    let text = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    let colors = line
        .spans
        .iter()
        .filter(|span| {
            span.content != "context 45K/100K ("
                && span.content != ")"
                && !["[", "]", "█", "░"].contains(&span.content.as_ref())
        })
        .filter_map(|span| span.style.fg)
        .collect::<std::collections::HashSet<_>>();

    assert_eq!(text, "context 45K/100K ([██████░░░░] 55.0% left)");
    assert!(
        colors.len() > 1,
        "the percentage should use the rainbow ramp"
    );
}

#[test]
fn context_percentage_stops_at_zero_after_the_limit() {
    let mut app = App {
        context_window: 100_000,
        ..App::default()
    };
    app.state.context_tokens = Some(120_000);

    let text = app
        .context_line()
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();

    assert_eq!(text, "context 120K/100K ([░░░░░░░░░░] 0.0% left)");
}

#[test]
fn the_context_bar_tracks_the_remaining_share() {
    let text = |app: &App| {
        app.context_spans()
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    };
    let mut app = App {
        context_window: 100_000,
        ..App::default()
    };

    app.state.context_tokens = Some(0);
    assert_eq!(text(&app), "context 0/100K ([██████████] 100.0% left)");

    app.state.context_tokens = Some(45_000);
    assert_eq!(text(&app), "context 45K/100K ([██████░░░░] 55.0% left)");
    assert!(
        app.context_spans()
            .iter()
            .filter(|span| span.content.contains('█'))
            .filter_map(|span| span.style.fg)
            .collect::<std::collections::HashSet<_>>()
            .len()
            > 1,
        "the filled bar should ride the rainbow ramp"
    );

    app.state.context_tokens = Some(100_000);
    assert_eq!(text(&app), "context 100K/100K ([░░░░░░░░░░] 0.0% left)");

    app.state.context_tokens = None;
    assert_eq!(text(&app), "context ?/100K (?% left)");
}

#[test]
fn the_spinner_word_stays_whole_as_the_glyphs_rotate() {
    let (mut app, mut terminal) = app_with_size(40, 8);
    app.state.turn_in_progress = true;

    app.advance_spinner();
    let rows = drawn(&mut app, &mut terminal);

    assert!(rows.iter().any(|row| row.contains("h-ing...")), "{rows:?}");
}

#[test]
fn subagents_render_below_the_main_model_status_line() {
    use h_core::event::{SubagentRunState, SubagentView};

    let (mut app, mut terminal) = app_with_size(90, 12);

    app.handle_agent_event(AgentViewEvent::Startup {
        model: "gbu-gemini-4-neon".to_owned(),
        thinking_effort: Some("medium".to_owned()),
    });
    app.handle_agent_event(AgentViewEvent::Subagents(vec![
        SubagentView {
            id: "sub_1".to_owned(),
            name: "Reviewer".to_owned(),
            model: "deepseek-flash".to_owned(),
            thinking_effort: Some("low".to_owned()),
            state: SubagentRunState::Running,
            detail: None,
        },
        SubagentView {
            id: "sub_2".to_owned(),
            name: "Explorer".to_owned(),
            model: "gbu-gemini-4-neon".to_owned(),
            thinking_effort: Some("medium".to_owned()),
            state: SubagentRunState::Error,
            detail: None,
        },
    ]));

    let rows = drawn(&mut app, &mut terminal);
    let len = rows.len();

    assert!(
        rows[len - 3].starts_with("gbu-gemini-4-neon · medium"),
        "main status line stays directly above subagents: {rows:?}"
    );
    assert!(
        rows[len - 2].starts_with("- Reviewer (deepseek-flash · low)")
            && rows[len - 2].ends_with("running..."),
        "first subagent row should render below main status line: {rows:?}"
    );
    assert!(
        rows[len - 1].starts_with("- Explorer (gbu-gemini-4-neon · medium)")
            && rows[len - 1].ends_with("error"),
        "second subagent row should render at the very bottom: {rows:?}"
    );

    // Starting a fresh session clears the subagent rows back to zero height.
    app.handle_agent_event(AgentViewEvent::SessionStarted);
    let rows = drawn(&mut app, &mut terminal);
    assert!(
        rows.last()
            .is_some_and(|row| row.starts_with("gbu-gemini-4-neon · medium")),
        "clearing session restores main status line to the bottom row: {rows:?}"
    );
}

#[test]
fn subagents_bar_caps_at_five_rows_with_overflow_summary() {
    use h_core::event::{SubagentRunState, SubagentView};

    let (mut app, mut terminal) = app_with_size(80, 14);
    let list = (1..=7)
        .map(|i| SubagentView {
            id: format!("sub_{i}"),
            name: format!("Worker{i}"),
            model: "deepseek-flash".to_owned(),
            thinking_effort: None,
            state: SubagentRunState::Idle,
            detail: None,
        })
        .collect();

    app.handle_agent_event(AgentViewEvent::Subagents(list));
    assert_eq!(app.subagents_height(), 5);

    let rows = drawn(&mut app, &mut terminal);
    let len = rows.len();
    assert!(
        rows[len - 5].starts_with("- Worker1 (deepseek-flash)") && rows[len - 5].ends_with("idle"),
        "{rows:?}"
    );
    assert!(
        rows[len - 2].starts_with("- Worker4 (deepseek-flash)") && rows[len - 2].ends_with("idle"),
        "{rows:?}"
    );
    assert!(
        rows[len - 1].contains("+3 more subagents"),
        "fifth row should summarize remaining subagents: {rows:?}"
    );
}

#[test]
fn a_running_subagent_keeps_a_row_when_settled_ones_overflow() {
    use h_core::event::{SubagentRunState, SubagentView};

    let (mut app, mut terminal) = app_with_size(80, 14);
    let idle = (1..=5).map(|i| SubagentView {
        id: format!("sub_{i}"),
        name: format!("Worker{i}"),
        model: "deepseek-flash".to_owned(),
        thinking_effort: None,
        state: SubagentRunState::Idle,
        detail: None,
    });
    let running = SubagentView {
        id: "sub_6".to_owned(),
        name: "LateWorker".to_owned(),
        model: "deepseek-flash".to_owned(),
        thinking_effort: None,
        state: SubagentRunState::Running,
        detail: Some("running...".to_owned()),
    };
    app.handle_agent_event(AgentViewEvent::Subagents(
        idle.chain(std::iter::once(running)).collect(),
    ));

    let rows = drawn(&mut app, &mut terminal);

    assert!(
        rows.iter().any(|row| row.contains("LateWorker")),
        "the running subagent must not be hidden behind the overflow row: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("+2 more subagents")),
        "the two eldest settled subagents should overflow: {rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("Worker4")),
        "settled subagents must yield their rows to the running one: {rows:?}"
    );
}

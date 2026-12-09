//! The conversation as the view models it.
//!
//! This is what the terminal front end draws from, and it holds no drawing of
//! its own: agent events fold into [`RenderUnit`]s here, and [`group_units`]
//! decides how those are grouped. Keeping it apart from `tui` is what lets both
//! be tested without a terminal.

use std::time::Duration;

use h_core::{
    context::SearchView,
    event::{AgentViewEvent, ContextBreakdown, SubagentView},
    tool::{DisplayBlock, Presentation, ToolCallId, ToolCallStatus},
};

use crate::ui::markdown::{MarkdownBlock, parse_markdown};

pub mod markdown;

impl TryFrom<AgentViewEvent> for RenderUnit {
    type Error = anyhow::Error;

    fn try_from(value: AgentViewEvent) -> Result<Self, Self::Error> {
        match value {
            AgentViewEvent::Startup { .. } => anyhow::bail!("must update startup state"),
            AgentViewEvent::TextDelta(_) => anyhow::bail!("must merge text delta"),
            AgentViewEvent::TurnStart
            | AgentViewEvent::TokenUsage { .. }
            | AgentViewEvent::ContextBreakdown(_)
            | AgentViewEvent::SessionUsage { .. }
            | AgentViewEvent::SessionStarted
            | AgentViewEvent::SessionForked { .. }
            | AgentViewEvent::CommandFinished(_)
            | AgentViewEvent::TurnFinished { .. }
            | AgentViewEvent::Subagents(_) => {
                anyhow::bail!("should not be rendered")
            }
            AgentViewEvent::ContextCompacted => {
                Ok(RenderUnit::Notice("context compacted".to_owned()))
            }
            AgentViewEvent::Notice(message) => Ok(RenderUnit::Notice(message)),
            AgentViewEvent::Prompt(prompt) => Ok(RenderUnit::Prompt(prompt)),
            AgentViewEvent::Search(search) => Ok(RenderUnit::Search(search)),
            AgentViewEvent::Tool(presentation) => Ok(RenderUnit::Tool(presentation)),
            AgentViewEvent::Completed => Ok(RenderUnit::Separator),
            AgentViewEvent::Err(e) => Ok(RenderUnit::Err(e)),
        }
    }
}

impl TryFrom<&AgentViewEvent> for RenderUnit {
    type Error = anyhow::Error;

    fn try_from(value: &AgentViewEvent) -> Result<Self, Self::Error> {
        value.clone().try_into()
    }
}

fn parse_units(
    events: &mut Vec<AgentViewEvent>,
    units: &mut Vec<RenderUnit>,
) -> anyhow::Result<()> {
    for unit in preprocess_events(events)? {
        match unit {
            RenderUnit::Text(next) => match units.last_mut() {
                Some(RenderUnit::Text(text)) => text.push_str(&next),
                _ => units.push(RenderUnit::Text(next)),
            },
            RenderUnit::Separator => {
                finalize_response_markdown(units);
                if !matches!(units.last(), Some(RenderUnit::Separator)) {
                    units.push(RenderUnit::Separator);
                }
            }
            RenderUnit::Tool(presentation) => {
                let current = units.iter_mut().find_map(|unit| match unit {
                    RenderUnit::Tool(current) if current.call_id == presentation.call_id => {
                        Some(current)
                    }
                    _ => None,
                });

                match current {
                    Some(current) => *current = presentation,
                    None => units.push(RenderUnit::Tool(presentation)),
                }
            }
            RenderUnit::Search(search) => {
                let current = units.iter_mut().find_map(|unit| match unit {
                    RenderUnit::Search(current) if current.id() == search.id() => Some(current),
                    _ => None,
                });

                match current {
                    Some(current) => *current = search,
                    None => units.push(RenderUnit::Search(search)),
                }
            }
            // Background notices (such as async compartment generation) can
            // arrive mid-stream; place them just before the active response
            // tail so subsequent text deltas keep merging into one paragraph.
            RenderUnit::Notice(_) if matches!(units.last(), Some(RenderUnit::Text(_))) => {
                let insert_at = units.len() - 1;
                units.insert(insert_at, unit);
            }
            unit => units.push(unit),
        }
    }

    events.clear();
    Ok(())
}

fn finalize_response_markdown(units: &mut [RenderUnit]) {
    let response_start = units
        .iter()
        .rposition(|unit| matches!(unit, RenderUnit::Separator))
        .map_or(0, |index| index + 1);

    for unit in &mut units[response_start..] {
        if let RenderUnit::Text(source) = unit {
            let source = std::mem::take(source);
            *unit = RenderUnit::ParsedMarkdown(parse_markdown(&source));
        }
    }
}

fn preprocess_events(events: &[AgentViewEvent]) -> anyhow::Result<Vec<RenderUnit>> {
    let mut units = Vec::new();
    let mut text = String::new();

    for event in events {
        match event {
            AgentViewEvent::TextDelta(delta) => text.push_str(delta),
            event => {
                if !text.is_empty() {
                    units.push(RenderUnit::Text(std::mem::take(&mut text)));
                }

                units.push(event.try_into()?);
            }
        }
    }

    if !text.is_empty() {
        units.push(RenderUnit::Text(text));
    }

    Ok(units)
}

#[derive(Debug, Clone)]
pub enum RenderUnit {
    Text(String),
    /// Duration and locally estimated token usage kept in the transcript so the
    /// turn summary survives scrolling away from it.
    Done(Duration, Option<usize>),
    ParsedMarkdown(Vec<MarkdownBlock>),
    Search(SearchView),
    Tool(Presentation),
    Prompt(String),
    Notice(String),
    Separator,
    Err(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupInfo {
    pub model: String,
    pub thinking_effort: Option<String>,
}

#[derive(Debug, Default)]
pub struct ViewState {
    pub startup: Option<StartupInfo>,
    pub units: Vec<RenderUnit>,
    pub turn_in_progress: bool,
    pub context_tokens: Option<usize>,
    pub context_breakdown: Option<ContextBreakdown>,
    pub turn_tokens: Option<usize>,
    /// Provider-reported totals for the whole session, driving the cache
    /// statistic on the status line. Zero until the first request settles.
    pub session_input_tokens: usize,
    pub session_output_tokens: usize,
    pub session_cached_tokens: usize,
    pub session_cache_write_tokens: usize,
    /// Whether tool presentations expand their `detail_blocks` and unfold
    /// aggregated `Explore` runs. Toggled interactively with Ctrl+O.
    pub verbose: bool,
    /// Latest snapshot of active and recent subagents for the bottom status bar.
    pub subagents: Vec<SubagentView>,
    /// Bumped when drawable transcript content changes.
    pub revision: u64,
    /// Bumped alongside `revision` when only the streaming response tail changed.
    /// A renderer can then preserve every completed entry before that tail.
    pub tail_revision: u64,
}

impl ViewState {
    pub fn push_unit(&mut self, unit: RenderUnit) {
        self.units.push(unit);
        self.changed();
    }

    pub fn toggle_verbose(&mut self) {
        self.verbose = !self.verbose;
        self.changed();
    }

    fn reset_session_status(&mut self) {
        self.session_input_tokens = 0;
        self.session_output_tokens = 0;
        self.session_cached_tokens = 0;
        self.session_cache_write_tokens = 0;
        self.subagents.clear();
    }

    fn changed(&mut self) {
        self.revision += 1;
    }

    fn tail_changed(&mut self) {
        self.revision += 1;
        self.tail_revision += 1;
    }
}

pub fn reduce_view_event(state: &mut ViewState, event: AgentViewEvent) -> anyhow::Result<()> {
    match event {
        AgentViewEvent::Startup {
            model,
            thinking_effort,
        } => {
            state.startup = Some(StartupInfo {
                model,
                thinking_effort,
            });
            state.changed();
            Ok(())
        }
        AgentViewEvent::TurnStart => {
            state.turn_in_progress = true;
            state.turn_tokens = None;
            Ok(())
        }
        AgentViewEvent::TokenUsage { context, turn } => {
            state.context_tokens = context;
            state.turn_tokens = turn;
            Ok(())
        }
        AgentViewEvent::ContextBreakdown(breakdown) => {
            state.context_breakdown = breakdown;
            Ok(())
        }
        AgentViewEvent::SessionUsage {
            input_tokens,
            output_tokens,
            cached_tokens,
            cache_write_tokens,
        } => {
            state.session_input_tokens = input_tokens;
            state.session_output_tokens = output_tokens;
            state.session_cached_tokens = cached_tokens;
            state.session_cache_write_tokens = cache_write_tokens;
            state.changed();
            Ok(())
        }
        AgentViewEvent::SessionStarted => {
            state.units.clear();
            state.turn_in_progress = false;
            state.context_tokens = None;
            state.context_breakdown = None;
            state.turn_tokens = None;
            state.reset_session_status();
            state.changed();
            Ok(())
        }
        AgentViewEvent::SessionForked { parent_id, session_id } => {
            state.turn_tokens = None;
            state.reset_session_status();
            state.push_unit(RenderUnit::Notice(format!("Forked session: {session_id}")));
            state.push_unit(RenderUnit::Notice(format!("Parent: h --resume {parent_id}")));
            Ok(())
        }
        AgentViewEvent::Subagents(subagents) => {
            state.subagents = subagents;
            Ok(())
        }
        AgentViewEvent::CommandFinished(_) => Ok(()),
        AgentViewEvent::TurnFinished { .. } => {
            state.turn_in_progress = false;
            Ok(())
        }
        AgentViewEvent::TextDelta(delta) => {
            if delta.is_empty() {
                return Ok(());
            }

            parse_units(
                &mut vec![AgentViewEvent::TextDelta(delta)],
                &mut state.units,
            )?;
            state.tail_changed();
            Ok(())
        }
        event => {
            parse_units(&mut vec![event], &mut state.units)?;
            state.changed();
            Ok(())
        }
    }
}

/// Tools whose whole effect is to look at something. A run of them collapses into
/// one Explore block: a reader usually cares that exploring happened, not about
/// each file it touched.
const EXPLORATORY_TOOLS: [&str; 3] = ["ReadFile", "Grep", "Fetch"];

/// File-modifying tools that collapse into one Edit block when several finish
/// consecutively in compact mode.
const EDITING_TOOLS: [&str; 2] = ["Edit", "WriteFile"];

/// Shell execution tool whose finished runs collapse into one Bash block while
/// any currently running command stays expanded with live progress.
const BASH_TOOLS: [&str; 1] = ["Bash"];

/// Up to this many distinct targets are named; beyond it the group reports a
/// count, so a long run of reads stays as compact as a short one.
const NAMED_TARGET_LIMIT: usize = 3;

/// Maximum length of a single command target inside a collapsed Bash summary.
const BASH_SUMMARY_CMD_MAX_CHARS: usize = 72;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolGroupKind {
    Explore,
    Edit,
    Bash,
}

/// What a tool counts when there are too many targets to name.
fn counted_noun(tool: &str, count: usize) -> String {
    let noun = match tool {
        "ReadFile" | "Edit" | "WriteFile" => "file",
        "Grep" => "path",
        "Fetch" => "url",
        "Bash" => "command",
        _ => "call",
    };

    match count {
        1 => format!("1 {noun}"),
        _ => format!("{count} {noun}s"),
    }
}

/// Only finished tools collapse. A running tool keeps its own row so its
/// spinner (and live streaming output for Bash) stays visible, and a failed one
/// keeps its own row so the failure is not buried inside a count.
fn collapsible_group_kind(presentation: &Presentation) -> Option<ToolGroupKind> {
    if !matches!(presentation.status, ToolCallStatus::Succeeded) {
        return None;
    }

    tool_group_kind(&presentation.name)
}

pub(crate) fn tool_group_kind(name: &str) -> Option<ToolGroupKind> {
    if EXPLORATORY_TOOLS.contains(&name) {
        Some(ToolGroupKind::Explore)
    } else if EDITING_TOOLS.contains(&name) {
        Some(ToolGroupKind::Edit)
    } else if BASH_TOOLS.contains(&name) {
        Some(ToolGroupKind::Bash)
    } else {
        None
    }
}

/// Images a folded run carried. Collapsing a group must not silently drop the
/// one block whose whole point is that it cannot be summarized.
fn folded_images(run: &[&Presentation]) -> Vec<DisplayBlock> {
    run.iter()
        .flat_map(|presentation| {
            presentation
                .blocks
                .iter()
                .chain(presentation.detail_blocks.iter())
        })
        .filter(|block| matches!(block, DisplayBlock::Image { .. }))
        .cloned()
        .collect()
}

/// Folds a run of exploratory presentations into one synthetic presentation, so
/// the ordinary tool rendering draws it — title, glyphs and all.
pub fn explore_presentation(run: &[&Presentation]) -> Presentation {
    let mut blocks = summarize_tool_targets(run);
    blocks.extend(folded_images(run));

    Presentation {
        call_id: run
            .first()
            .map(|presentation| presentation.call_id.clone())
            .unwrap_or_else(|| ToolCallId(String::new())),
        name: "Explore".to_owned(),
        label: "aggregator".to_owned(),
        target: Some(counted_noun("", run.len())),
        status: ToolCallStatus::Succeeded,
        blocks,
        detail_blocks: Vec::new(),
    }
}

/// Folds a run of finished Edit / WriteFile presentations into one synthetic
/// presentation, naming touched files and summing their `"-X +Y lines"` totals.
pub fn edit_presentation(run: &[&Presentation]) -> Presentation {
    let mut blocks = summarize_tool_targets(run);

    let mut total_removed = 0_usize;
    let mut total_added = 0_usize;
    let mut has_diff_summary = false;

    for presentation in run {
        for block in &presentation.blocks {
            if let DisplayBlock::Summary(summary) = block
                && let Some((removed, added)) = parse_diff_counts(summary)
            {
                total_removed = total_removed.saturating_add(removed);
                total_added = total_added.saturating_add(added);
                has_diff_summary = true;
            }
        }
    }

    if has_diff_summary {
        blocks.push(DisplayBlock::Summary(format!(
            "-{total_removed} +{total_added} lines"
        )));
    }

    blocks.extend(folded_images(run));

    Presentation {
        call_id: run
            .first()
            .map(|presentation| presentation.call_id.clone())
            .unwrap_or_else(|| ToolCallId(String::new())),
        name: "Edit".to_owned(),
        label: "aggregator".to_owned(),
        target: Some(counted_noun("", run.len())),
        status: ToolCallStatus::Succeeded,
        blocks,
        detail_blocks: Vec::new(),
    }
}

/// Folds a run of finished Bash presentations into one synthetic presentation,
/// listing up to [`NAMED_TARGET_LIMIT`] commands and collapsing the rest.
pub fn bash_presentation(run: &[&Presentation]) -> Presentation {
    let mut blocks = Vec::new();

    for presentation in run.iter().take(NAMED_TARGET_LIMIT) {
        let cmd = presentation
            .target
            .as_deref()
            .map(compact_command_label)
            .unwrap_or_else(|| "command".to_owned());
        blocks.push(DisplayBlock::Summary(cmd));
    }

    if run.len() > NAMED_TARGET_LIMIT {
        let remaining = run.len() - NAMED_TARGET_LIMIT;
        blocks.push(DisplayBlock::Summary(format!("... +{remaining} more")));
    }

    blocks.extend(folded_images(run));

    Presentation {
        call_id: run
            .first()
            .map(|presentation| presentation.call_id.clone())
            .unwrap_or_else(|| ToolCallId(String::new())),
        name: "Bash".to_owned(),
        label: "aggregator".to_owned(),
        target: Some(counted_noun("Bash", run.len())),
        status: ToolCallStatus::Succeeded,
        blocks,
        detail_blocks: Vec::new(),
    }
}

/// Folds any collapsed tool group into its synthetic [`Presentation`].
pub fn group_presentation(kind: ToolGroupKind, run: &[&Presentation]) -> Presentation {
    match kind {
        ToolGroupKind::Explore => explore_presentation(run),
        ToolGroupKind::Edit => edit_presentation(run),
        ToolGroupKind::Bash => bash_presentation(run),
    }
}

fn summarize_tool_targets(run: &[&Presentation]) -> Vec<DisplayBlock> {
    let mut tools: Vec<(&str, Vec<&str>)> = Vec::new();

    for presentation in run {
        let targets = match tools
            .iter_mut()
            .find(|(name, _)| *name == presentation.name.as_str())
        {
            Some((_, targets)) => targets,
            None => {
                tools.push((presentation.name.as_str(), Vec::new()));
                &mut tools.last_mut().expect("just pushed").1
            }
        };

        // The same file touched twice is one file, not two.
        if let Some(target) = presentation.target.as_deref()
            && !targets.contains(&target)
        {
            targets.push(target);
        }
    }

    tools
        .into_iter()
        .map(|(name, targets)| {
            let detail = if targets.is_empty() {
                counted_noun(name, 0)
            } else if targets.len() <= NAMED_TARGET_LIMIT {
                targets.join(", ")
            } else {
                counted_noun(name, targets.len())
            };

            DisplayBlock::Summary(format!("{name} {detail}"))
        })
        .collect()
}

fn parse_diff_counts(summary: &str) -> Option<(usize, usize)> {
    let rest = summary.strip_prefix('-')?;
    let (removed_str, after_removed) = rest.split_once(" +")?;
    let added_str = after_removed.strip_suffix(" lines")?;
    let removed = removed_str.parse::<usize>().ok()?;
    let added = added_str.parse::<usize>().ok()?;
    Some((removed, added))
}

fn compact_command_label(raw: &str) -> String {
    let single_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let truncated: String = chars.by_ref().take(BASH_SUMMARY_CMD_MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

/// A unit as it will be drawn: on its own, as a single tool, or as a run of
/// finished tools folded together.
pub enum RenderGroup<'a> {
    Unit(&'a RenderUnit),
    Tool(&'a Presentation),
    Explore(Vec<&'a Presentation>),
    Edit(Vec<&'a Presentation>),
    Bash(Vec<&'a Presentation>),
}

/// Groups transcript units according to the active verbosity mode.
///
/// In compact mode (`verbose == false`), consecutive finished exploratory,
/// editing, and bash tools collapse into grouped entries. In verbose mode
/// (`verbose == true`), every tool renders individually so its detailed blocks
/// are visible.
pub fn group_units_for_mode(units: &[RenderUnit], verbose: bool) -> Vec<RenderGroup<'_>> {
    if !verbose {
        return group_units(units);
    }

    units
        .iter()
        .filter(|unit| !matches!(unit, RenderUnit::Separator))
        .map(|unit| match unit {
            RenderUnit::Tool(presentation) => RenderGroup::Tool(presentation),
            other => RenderGroup::Unit(other),
        })
        .collect()
}

/// Collapses each run of two or more finished exploratory, editing, or bash
/// tools. A lone tool is left alone — naming the one target it touched says
/// more than a count would.
pub fn group_units(units: &[RenderUnit]) -> Vec<RenderGroup<'_>> {
    let mut groups: Vec<RenderGroup<'_>> = Vec::new();

    for unit in units {
        // Each tool round ends with one, so reads arrive with separators between
        // them. Nothing draws them, so nothing should be split by them either.
        if matches!(unit, RenderUnit::Separator) {
            continue;
        }

        let collapsible = match unit {
            RenderUnit::Tool(presentation) => {
                collapsible_group_kind(presentation).map(|kind| (kind, presentation))
            }
            _ => None,
        };

        match (collapsible, groups.last_mut()) {
            (Some((ToolGroupKind::Explore, p)), Some(RenderGroup::Explore(run))) => run.push(p),
            (Some((ToolGroupKind::Edit, p)), Some(RenderGroup::Edit(run))) => run.push(p),
            (Some((ToolGroupKind::Bash, p)), Some(RenderGroup::Bash(run))) => run.push(p),
            (Some((ToolGroupKind::Explore, p)), _) => groups.push(RenderGroup::Explore(vec![p])),
            (Some((ToolGroupKind::Edit, p)), _) => groups.push(RenderGroup::Edit(vec![p])),
            (Some((ToolGroupKind::Bash, p)), _) => groups.push(RenderGroup::Bash(vec![p])),
            (None, _) => groups.push(RenderGroup::Unit(unit)),
        }
    }

    // A run of one was never a run; give the tool its own detailed row back.
    for group in &mut groups {
        match group {
            RenderGroup::Explore(run) | RenderGroup::Edit(run) | RenderGroup::Bash(run)
                if run.len() == 1 =>
            {
                *group = RenderGroup::Tool(run[0]);
            }
            _ => {}
        }
    }

    groups
}

#[cfg(test)]
mod view_event_tests {
    use super::*;
    use h_core::{
        context::{SearchAction, SearchStatus},
        tool::{ToolCallId, ToolCallStatus},
    };

    fn explored(name: &str, target: &str) -> RenderUnit {
        tool_unit(name, target, ToolCallStatus::Succeeded)
    }

    fn tool_unit(name: &str, target: &str, status: ToolCallStatus) -> RenderUnit {
        RenderUnit::Tool(Presentation {
            call_id: ToolCallId(format!("{name}-{target}")),
            name: name.to_owned(),
            label: "built-in".to_owned(),
            target: Some(target.to_owned()),
            status,
            blocks: Vec::new(),
            detail_blocks: Vec::new(),
        })
    }

    /// The `└ ` summary lines an Explore group would draw, and its title target.
    fn explore_of(units: &[RenderUnit]) -> (String, Vec<String>) {
        let groups = group_units(units);

        let [RenderGroup::Explore(run)] = groups.as_slice() else {
            panic!(
                "expected exactly one Explore group, got {} groups",
                groups.len()
            );
        };

        let folded = explore_presentation(run);
        let summaries = folded
            .blocks
            .iter()
            .map(|block| match block {
                DisplayBlock::Summary(summary) => summary.clone(),
                other => panic!("expected summaries, got {other:?}"),
            })
            .collect();

        (folded.target.clone().unwrap_or_default(), summaries)
    }

    /// Reproduces the live sequence: each tool round ends with `Completed`, so
    /// two reads arrive with a separator between them.
    #[test]
    fn a_run_of_reads_folds_across_the_separators_between_rounds() {
        let mut state = ViewState::default();

        for (index, target) in ["a.rs", "b.rs", "c.rs"].into_iter().enumerate() {
            let RenderUnit::Tool(mut presentation) = explored("ReadFile", target) else {
                unreachable!("explored builds a tool unit")
            };
            presentation.call_id = ToolCallId(format!("call-{index}"));

            reduce_view_event(&mut state, AgentViewEvent::Tool(presentation)).unwrap();
            reduce_view_event(&mut state, AgentViewEvent::Completed).unwrap();
        }

        let groups = group_units(&state.units);

        assert!(
            matches!(groups.as_slice(), [RenderGroup::Explore(run)] if run.len() == 3),
            "separators are not drawn, so they must not break a run either: {} groups",
            groups.len()
        );
    }

    #[test]
    fn a_run_of_reads_folds_into_one_explore_group() {
        let (target, summaries) = explore_of(&[
            explored("ReadFile", "src/agent.rs"),
            explored("ReadFile", "src/ui.rs"),
            explored("Grep", "src/"),
        ]);

        assert_eq!(target, "3 calls");
        assert_eq!(
            summaries,
            ["ReadFile src/agent.rs, src/ui.rs", "Grep src/"],
            "each tool gets a line, in the order it first appeared"
        );
    }

    #[test]
    fn many_targets_are_counted_instead_of_named() {
        let (_, summaries) = explore_of(&[
            explored("ReadFile", "a.rs"),
            explored("ReadFile", "b.rs"),
            explored("ReadFile", "c.rs"),
            explored("ReadFile", "d.rs"),
        ]);

        assert_eq!(summaries, ["ReadFile 4 files"], "over the naming limit");
    }

    #[test]
    fn the_naming_limit_is_inclusive() {
        let (_, summaries) = explore_of(&[
            explored("ReadFile", "a.rs"),
            explored("ReadFile", "b.rs"),
            explored("ReadFile", "c.rs"),
        ]);

        assert_eq!(summaries, ["ReadFile a.rs, b.rs, c.rs"]);
    }

    #[test]
    fn each_tool_counts_in_its_own_terms() {
        let (_, summaries) = explore_of(&[
            explored("Grep", "a"),
            explored("Grep", "b"),
            explored("Grep", "c"),
            explored("Grep", "d"),
            explored("Fetch", "http://1"),
            explored("Fetch", "http://2"),
            explored("Fetch", "http://3"),
            explored("Fetch", "http://4"),
        ]);

        assert_eq!(summaries, ["Grep 4 paths", "Fetch 4 urls"]);
    }

    #[test]
    fn the_same_file_read_twice_counts_once() {
        let (target, summaries) = explore_of(&[
            explored("ReadFile", "same.rs"),
            explored("ReadFile", "same.rs"),
        ]);

        assert_eq!(target, "2 calls", "the calls really did happen");
        assert_eq!(summaries, ["ReadFile same.rs"], "but it is one file");
    }

    #[test]
    fn a_lone_read_keeps_its_own_row() {
        let units = [explored("ReadFile", "src/agent.rs")];
        let groups = group_units(&units);

        assert!(
            matches!(groups.as_slice(), [RenderGroup::Tool(_)]),
            "naming the one file says more than \"1 file\" would"
        );
    }

    #[test]
    fn a_writing_tool_breaks_a_run_in_two() {
        let units = [
            explored("ReadFile", "a.rs"),
            explored("ReadFile", "b.rs"),
            tool_unit("Edit", "a.rs", ToolCallStatus::Succeeded),
            explored("ReadFile", "c.rs"),
            explored("ReadFile", "d.rs"),
        ];
        let groups = group_units(&units);

        assert!(
            matches!(
                groups.as_slice(),
                [
                    RenderGroup::Explore(first),
                    RenderGroup::Tool(edit),
                    RenderGroup::Explore(second),
                ] if first.len() == 2 && edit.name == "Edit" && second.len() == 2
            ),
            "an edit is not exploration and must stay where it happened"
        );
    }

    #[test]
    fn an_unfinished_or_failed_read_stays_visible_on_its_own() {
        for status in [
            ToolCallStatus::Running,
            ToolCallStatus::Failed {
                message: "denied".to_owned(),
            },
        ] {
            let units = [
                explored("ReadFile", "a.rs"),
                explored("ReadFile", "b.rs"),
                tool_unit("ReadFile", "c.rs", status.clone()),
            ];
            let groups = group_units(&units);

            assert!(
                matches!(
                    groups.as_slice(),
                    [RenderGroup::Explore(run), RenderGroup::Unit(_)] if run.len() == 2
                ),
                "{status:?} must not be buried in a count: {} groups",
                groups.len()
            );
        }
    }

    #[test]
    fn prose_between_reads_keeps_them_apart() {
        let units = [
            explored("ReadFile", "a.rs"),
            RenderUnit::Text("thinking".to_owned()),
            explored("ReadFile", "b.rs"),
        ];
        let groups = group_units(&units);

        assert_eq!(groups.len(), 3, "neither read has a neighbour to fold with");
        assert!(matches!(
            groups.as_slice(),
            [
                RenderGroup::Tool(_),
                RenderGroup::Unit(RenderUnit::Text(_)),
                RenderGroup::Tool(_),
            ]
        ));
    }

    fn presentation(status: ToolCallStatus) -> Presentation {
        Presentation {
            call_id: ToolCallId("call-1".to_owned()),
            name: "Test Tool".to_owned(),
            label: "tool".to_owned(),
            target: None,
            status,
            blocks: Vec::new(),
            detail_blocks: Vec::new(),
        }
    }

    #[test]
    fn startup_event_updates_banner_state_without_adding_a_render_unit() {
        let mut state = ViewState::default();

        reduce_view_event(
            &mut state,
            AgentViewEvent::Startup {
                model: "gpt-5.6-sol".to_owned(),
                thinking_effort: Some("high".to_owned()),
            },
        )
        .unwrap();

        assert_eq!(
            state.startup,
            Some(StartupInfo {
                model: "gpt-5.6-sol".to_owned(),
                thinking_effort: Some("high".to_owned()),
            })
        );
        assert!(state.units.is_empty());
    }

    #[test]
    fn startup_state_survives_content_and_is_replaced_by_updates() {
        let mut state = ViewState::default();
        reduce_view_event(
            &mut state,
            AgentViewEvent::Startup {
                model: "first-model".to_owned(),
                thinking_effort: None,
            },
        )
        .unwrap();
        state.units.push(RenderUnit::Prompt("hello".to_owned()));

        reduce_view_event(
            &mut state,
            AgentViewEvent::Startup {
                model: "second-model".to_owned(),
                thinking_effort: Some("xhigh".to_owned()),
            },
        )
        .unwrap();

        assert_eq!(state.units.len(), 1);
        assert!(matches!(&state.units[0], RenderUnit::Prompt(prompt) if prompt == "hello"));
        assert_eq!(
            state.startup,
            Some(StartupInfo {
                model: "second-model".to_owned(),
                thinking_effort: Some("xhigh".to_owned()),
            })
        );
    }

    #[test]
    fn token_usage_updates_the_current_context_and_running_turn() {
        let mut state = ViewState::default();

        reduce_view_event(&mut state, AgentViewEvent::TurnStart).unwrap();
        reduce_view_event(
            &mut state,
            AgentViewEvent::TokenUsage {
                context: Some(2_400),
                turn: Some(5_500),
            },
        )
        .unwrap();

        assert_eq!(state.context_tokens, Some(2_400));
        assert_eq!(state.turn_tokens, Some(5_500));

        reduce_view_event(&mut state, AgentViewEvent::TurnStart).unwrap();
        assert_eq!(state.turn_tokens, None, "a new turn starts a fresh total");
        assert_eq!(state.context_tokens, Some(2_400));
    }

    #[test]
    fn session_usage_drives_the_cache_statistic_and_resets_with_the_session() {
        let mut state = ViewState::default();

        reduce_view_event(
            &mut state,
            AgentViewEvent::SessionUsage {
                input_tokens: 100_000,
                output_tokens: 2_000,
                cached_tokens: 87_000,
                cache_write_tokens: 1_200,
            },
        )
        .unwrap();

        assert_eq!(state.session_input_tokens, 100_000);
        assert_eq!(state.session_output_tokens, 2_000);
        assert_eq!(state.session_cached_tokens, 87_000);
        assert_eq!(state.session_cache_write_tokens, 1_200);

        reduce_view_event(&mut state, AgentViewEvent::SessionStarted).unwrap();

        assert_eq!(state.session_input_tokens, 0);
        assert_eq!(state.session_cached_tokens, 0);
    }

    #[test]
    fn status_events_do_not_invalidate_the_transcript() {
        let mut state = ViewState::default();

        reduce_view_event(
            &mut state,
            AgentViewEvent::TextDelta("streaming".to_owned()),
        )
        .unwrap();
        let revision = state.revision;

        reduce_view_event(&mut state, AgentViewEvent::TurnStart).unwrap();
        reduce_view_event(
            &mut state,
            AgentViewEvent::TokenUsage {
                context: Some(2_400),
                turn: Some(5_500),
            },
        )
        .unwrap();
        reduce_view_event(
            &mut state,
            AgentViewEvent::TurnFinished {
                completed: false,
                error: None,
            },
        )
        .unwrap();

        assert_eq!(state.revision, revision);
    }

    #[test]
    fn text_deltas_are_recorded_as_tail_only_changes() {
        let mut state = ViewState::default();

        reduce_view_event(&mut state, AgentViewEvent::TextDelta("one".to_owned())).unwrap();
        reduce_view_event(&mut state, AgentViewEvent::TextDelta(" two".to_owned())).unwrap();

        assert_eq!(state.revision, 2);
        assert_eq!(state.tail_revision, 2);

        reduce_view_event(&mut state, AgentViewEvent::Completed).unwrap();

        assert_eq!(state.revision, 3);
        assert_eq!(state.tail_revision, 2);
    }

    #[test]
    fn context_compaction_becomes_a_notice() {
        let mut state = ViewState::default();

        reduce_view_event(&mut state, AgentViewEvent::ContextCompacted).unwrap();

        assert!(matches!(
            state.units.as_slice(),
            [RenderUnit::Notice(message)] if message == "context compacted"
        ));
    }

    #[test]
    fn notice_events_preserve_an_active_streaming_text_tail() {
        let mut state = ViewState::default();

        reduce_view_event(&mut state, AgentViewEvent::TextDelta("hello ".to_owned())).unwrap();
        reduce_view_event(
            &mut state,
            AgentViewEvent::Notice("Compartment #1 ready (§1-3§): refactor".to_owned()),
        )
        .unwrap();
        reduce_view_event(&mut state, AgentViewEvent::TextDelta("world".to_owned())).unwrap();

        assert!(matches!(
            state.units.as_slice(),
            [
                RenderUnit::Notice(message),
                RenderUnit::Text(text),
            ] if message == "Compartment #1 ready (§1-3§): refactor" && text == "hello world"
        ));
    }

    #[test]
    fn starting_a_session_clears_the_previous_view() {
        let mut state = ViewState {
            units: vec![RenderUnit::Prompt("old prompt".to_owned())],
            turn_in_progress: true,
            context_tokens: Some(2_400),
            turn_tokens: Some(5_500),
            ..ViewState::default()
        };

        reduce_view_event(&mut state, AgentViewEvent::SessionStarted).unwrap();

        assert!(state.units.is_empty());
        assert!(!state.turn_in_progress);
        assert_eq!(state.context_tokens, None);
        assert_eq!(state.turn_tokens, None);
    }

    #[test]
    fn merges_text_and_upserts_tool_presentations() {
        let mut units = Vec::new();
        let mut events = vec![
            AgentViewEvent::TextDelta("hello ".to_owned()),
            AgentViewEvent::TextDelta("world".to_owned()),
            AgentViewEvent::Tool(presentation(ToolCallStatus::Running)),
        ];

        parse_units(&mut events, &mut units).unwrap();

        assert!(matches!(&units[0], RenderUnit::Text(text) if text == "hello world"));
        assert!(matches!(
            &units[1],
            RenderUnit::Tool(tool) if matches!(tool.status, ToolCallStatus::Running)
        ));

        let mut events = vec![AgentViewEvent::Tool(presentation(
            ToolCallStatus::Succeeded,
        ))];
        parse_units(&mut events, &mut units).unwrap();

        assert_eq!(units.len(), 2);
        assert!(matches!(
            &units[1],
            RenderUnit::Tool(tool) if matches!(tool.status, ToolCallStatus::Succeeded)
        ));
    }

    #[test]
    fn search_events_replace_an_existing_search_with_the_same_id() {
        let running = SearchView::new("ws-1", SearchStatus::Running, None);
        let completed = SearchView::new(
            "ws-1",
            SearchStatus::Succeeded,
            Some(SearchAction::Query {
                query: "Rust async runtimes".to_owned(),
                sources: Vec::new(),
            }),
        );
        let mut state = ViewState::default();

        reduce_view_event(&mut state, AgentViewEvent::Search(running)).unwrap();
        reduce_view_event(&mut state, AgentViewEvent::Search(completed)).unwrap();

        assert!(matches!(
            state.units.as_slice(),
            [RenderUnit::Search(search)]
                if search.id() == "ws-1" && search.status() == SearchStatus::Succeeded
        ));
    }

    #[test]
    fn finalizes_text_when_response_completes() {
        let mut units = Vec::new();
        let mut events = vec![
            AgentViewEvent::TextDelta("**hello**".to_owned()),
            AgentViewEvent::Completed,
        ];

        parse_units(&mut events, &mut units).unwrap();

        assert!(matches!(
            &units[..],
            [
                RenderUnit::ParsedMarkdown(blocks),
                RenderUnit::Separator,
            ] if matches!(
                &blocks[..],
                [MarkdownBlock::Paragraph(content)]
                    if matches!(&content[..], [markdown::Inline::Strong(_)])
            )
        ));
    }

    #[test]
    fn finalizes_all_text_segments_in_the_current_response() {
        let tool = presentation(ToolCallStatus::Running);
        let mut units = Vec::new();
        let mut events = vec![
            AgentViewEvent::TextDelta("before".to_owned()),
            AgentViewEvent::Tool(tool),
            AgentViewEvent::TextDelta("after".to_owned()),
            AgentViewEvent::Completed,
        ];

        parse_units(&mut events, &mut units).unwrap();

        assert!(matches!(
            &units[..],
            [
                RenderUnit::ParsedMarkdown(_),
                RenderUnit::Tool(_),
                RenderUnit::ParsedMarkdown(_),
                RenderUnit::Separator,
            ]
        ));
    }

    #[test]
    fn completion_does_not_reparse_previous_responses_or_create_empty_markdown() {
        let historical = vec![MarkdownBlock::Paragraph(vec![markdown::Inline::Text(
            "history".to_owned(),
        )])];
        let mut units = vec![
            RenderUnit::ParsedMarkdown(historical.clone()),
            RenderUnit::Separator,
            RenderUnit::Tool(presentation(ToolCallStatus::Running)),
        ];
        let mut events = vec![AgentViewEvent::Completed, AgentViewEvent::Completed];

        parse_units(&mut events, &mut units).unwrap();

        assert_eq!(units.len(), 4);
        assert!(matches!(
            &units[0],
            RenderUnit::ParsedMarkdown(blocks) if blocks == &historical
        ));
        assert!(matches!(&units[2], RenderUnit::Tool(_)));
        assert!(matches!(&units[3], RenderUnit::Separator));
    }

    #[test]
    fn collapses_repeated_completion_separators() {
        let mut units = Vec::new();
        let mut events = vec![AgentViewEvent::Completed, AgentViewEvent::Completed];

        parse_units(&mut events, &mut units).unwrap();

        assert_eq!(units.len(), 1);
        assert!(matches!(units[0], RenderUnit::Separator));
    }

    #[test]
    fn verbose_mode_unfolds_explore_groups_and_bumps_revision() {
        let mut state = ViewState::default();
        state.push_unit(explored("ReadFile", "src/a.rs"));
        state.push_unit(explored("ReadFile", "src/b.rs"));

        let compact = group_units_for_mode(&state.units, false);
        assert_eq!(compact.len(), 1);
        assert!(matches!(
            compact[0],
            RenderGroup::Explore(ref run) if run.len() == 2
        ));

        let revision_before = state.revision;
        state.toggle_verbose();
        assert!(state.verbose);
        assert!(state.revision > revision_before);

        let verbose = group_units_for_mode(&state.units, state.verbose);
        assert_eq!(verbose.len(), 2);
        assert!(matches!(
            verbose[0],
            RenderGroup::Tool(presentation) if presentation.target.as_deref() == Some("src/a.rs")
        ));
        assert!(matches!(
            verbose[1],
            RenderGroup::Tool(presentation) if presentation.target.as_deref() == Some("src/b.rs")
        ));
    }

    #[test]
    fn consecutive_finished_edits_fold_and_sum_diff_counts() {
        let mut first = Presentation {
            call_id: ToolCallId("e-1".to_owned()),
            name: "Edit".to_owned(),
            label: "built-in".to_owned(),
            target: Some("src/a.rs".to_owned()),
            status: ToolCallStatus::Succeeded,
            blocks: vec![DisplayBlock::Summary("-3 +10 lines".to_owned())],
            detail_blocks: Vec::new(),
        };
        let second = Presentation {
            call_id: ToolCallId("e-2".to_owned()),
            name: "Edit".to_owned(),
            label: "built-in".to_owned(),
            target: Some("src/b.rs".to_owned()),
            status: ToolCallStatus::Succeeded,
            blocks: vec![DisplayBlock::Summary("-5 +2 lines".to_owned())],
            detail_blocks: Vec::new(),
        };
        let third = Presentation {
            call_id: ToolCallId("w-1".to_owned()),
            name: "WriteFile".to_owned(),
            label: "built-in".to_owned(),
            target: Some("src/c.rs".to_owned()),
            status: ToolCallStatus::Succeeded,
            blocks: vec![DisplayBlock::Summary("-0 +15 lines".to_owned())],
            detail_blocks: Vec::new(),
        };

        let units = [
            RenderUnit::Tool(first.clone()),
            RenderUnit::Tool(second),
            RenderUnit::Tool(third),
        ];

        let groups = group_units(&units);
        let [RenderGroup::Edit(run)] = groups.as_slice() else {
            panic!("expected one Edit group, got {} groups", groups.len());
        };
        let folded = edit_presentation(run);
        assert_eq!(folded.name, "Edit");
        assert_eq!(folded.target.as_deref(), Some("3 calls"));
        let summaries: Vec<&str> = folded
            .blocks
            .iter()
            .map(|b| match b {
                DisplayBlock::Summary(s) => s.as_str(),
                other => panic!("expected summary, got {other:?}"),
            })
            .collect();
        assert_eq!(
            summaries,
            vec![
                "Edit src/a.rs, src/b.rs",
                "WriteFile src/c.rs",
                "-8 +27 lines",
            ]
        );

        // Verbose mode unfolds them back to individual tool rows.
        let verbose = group_units_for_mode(&units, true);
        assert_eq!(verbose.len(), 3);
        assert!(matches!(verbose[0], RenderGroup::Tool(_)));

        // Running edit stays on its own and does not fold.
        first.status = ToolCallStatus::Running;
        let mixed = [RenderUnit::Tool(first)];
        assert!(matches!(
            group_units(&mixed).as_slice(),
            [RenderGroup::Unit(RenderUnit::Tool(_))]
        ));
    }

    #[test]
    fn finished_bash_commands_fold_while_running_and_failed_stay_separate() {
        let units = [
            tool_unit("Bash", "cargo fmt --check", ToolCallStatus::Succeeded),
            tool_unit("Bash", "cargo clippy", ToolCallStatus::Succeeded),
            tool_unit("Bash", "cargo test", ToolCallStatus::Succeeded),
            tool_unit("Bash", "git status", ToolCallStatus::Succeeded),
            tool_unit("Bash", "cargo build --release", ToolCallStatus::Running),
            tool_unit(
                "Bash",
                "false",
                ToolCallStatus::Failed {
                    message: "exit 1".to_owned(),
                },
            ),
        ];

        let groups = group_units(&units);
        assert_eq!(groups.len(), 3);

        let RenderGroup::Bash(run) = &groups[0] else {
            panic!("expected leading Bash group");
        };
        let folded = bash_presentation(run);
        assert_eq!(folded.name, "Bash");
        assert_eq!(folded.target.as_deref(), Some("4 commands"));
        let summaries: Vec<&str> = folded
            .blocks
            .iter()
            .map(|b| match b {
                DisplayBlock::Summary(s) => s.as_str(),
                other => panic!("expected summary, got {other:?}"),
            })
            .collect();
        assert_eq!(
            summaries,
            vec![
                "cargo fmt --check",
                "cargo clippy",
                "cargo test",
                "... +1 more",
            ]
        );

        assert!(matches!(
            groups[1],
            RenderGroup::Unit(RenderUnit::Tool(p)) if matches!(p.status, ToolCallStatus::Running)
        ));
        assert!(matches!(
            groups[2],
            RenderGroup::Unit(RenderUnit::Tool(p)) if matches!(p.status, ToolCallStatus::Failed { .. })
        ));
    }

    /// Folding a run rewrites its blocks from scratch, which must not throw away
    /// the images read tools put there — a screenshot the agent asked to see
    /// cannot be recovered by a summary line.
    #[test]
    fn folding_a_run_keeps_the_images_it_carried() {
        let read_with_image = |path: &str| {
            RenderUnit::Tool(Presentation {
                call_id: ToolCallId(format!("call-{path}")),
                name: "ReadFile".to_owned(),
                label: "built-in".to_owned(),
                target: Some(path.to_owned()),
                status: ToolCallStatus::Succeeded,
                blocks: vec![
                    DisplayBlock::Image {
                        path: path.to_owned(),
                        caption: None,
                        width: 4,
                        height: 4,
                        max_rows: 2,
                    },
                    DisplayBlock::Summary("4x4".to_owned()),
                ],
                detail_blocks: Vec::new(),
            })
        };

        let units = [read_with_image("a.png"), read_with_image("b.png")];

        let groups = group_units(&units);
        let [RenderGroup::Explore(run)] = groups.as_slice() else {
            panic!("expected one Explore group, got {} groups", groups.len());
        };

        let folded = explore_presentation(run);
        let images: Vec<&str> = folded
            .blocks
            .iter()
            .filter_map(|block| match block {
                DisplayBlock::Image { path, .. } => Some(path.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(images, ["a.png", "b.png"]);
    }
}

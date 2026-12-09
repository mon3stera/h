//! The turn spinner, the pending-command indicator, and the status line.

use std::time::Duration;

use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

use h_core::{
    command::Command,
    context::SearchStatus,
    event::{SubagentRunState, SubagentView},
    tool::ToolCallStatus,
};

use crate::{
    format_tokens, rainbow_spans,
    ui::{RenderUnit, ToolGroupKind, tool_group_kind},
};

use super::App;

/// The rotating glyphs. The word itself stays still; its colors chase instead.
const SPINNER: [&str; 4] = ["◜", "◝", "◟", "◞"];

pub(super) const SPINNER_PERIOD: Duration = Duration::from_millis(200);

const CHASE_WIDTH: usize = 4;
const THINKING_LABELS: [&str; 2] = ["h-ing...", "Thinking..."];

/// Pick once per turn/tab, not per frame, so the label doesn't flicker.
pub(super) fn thinking_label(number: usize) -> &'static str {
    THINKING_LABELS[number.saturating_sub(1) % THINKING_LABELS.len()]
}

/// Maximum rows reserved at the very bottom for subagent status entries.
const MAX_SUBAGENT_ROWS: usize = 5;

/// The main and read-only views share the animation, but show different controls.
pub(super) fn turn_spinner(
    label: &'static str,
    spinner: usize,
    chase: usize,
    elapsed: Option<Duration>,
    tokens: Option<usize>,
    hint: &'static str,
) -> Line<'static> {
    let muted = Style::default().fg(Color::DarkGray);
    let mut spans = vec![Span::styled(
        format!("{} ", SPINNER[spinner]),
        Style::default().fg(Color::Cyan),
    )];
    // Slide a four-character band through the word, then rest for a frame.
    let len = label.chars().count();
    let band_width = CHASE_WIDTH.min(len);
    let windows = len - band_width + 1;
    let band_start = (chase % (windows + 1)).checked_sub(1);
    spans.extend(label.chars().enumerate().map(|(index, character)| {
        let style = if band_start.is_some_and(|start| (start..start + band_width).contains(&index))
        {
            muted
        } else {
            Style::default()
        };
        Span::styled(character.to_string(), style)
    }));
    if let Some(elapsed) = elapsed {
        let tokens = tokens
            .map(|tokens| format!(" ↓ {}", format_tokens(tokens)))
            .unwrap_or_default();
        spans.push(Span::styled(
            format!(" ({}s{tokens})", elapsed.as_secs()),
            muted,
        ));
    }
    if !hint.is_empty() {
        spans.push(Span::styled(hint, muted));
    }
    Line::from(spans)
}

impl App {
    pub(super) fn advance_spinner(&mut self) {
        self.spinner = (self.spinner + 1) % SPINNER.len();
        self.chase = self.chase.wrapping_add(1);
    }

    pub(super) fn spinner_line(&self) -> Line<'static> {
        turn_spinner(
            self.spinner_label(),
            self.spinner,
            self.chase,
            self.started.map(|started| started.elapsed()),
            self.state.turn_tokens,
            "  Esc to cancel",
        )
    }

    fn spinner_label(&self) -> &'static str {
        let units = &self.state.units[self.turn_start_unit.min(self.state.units.len())..];
        for unit in units.iter().rev() {
            match unit {
                RenderUnit::Tool(tool) if matches!(tool.status, ToolCallStatus::Running) => {
                    return match tool_group_kind(&tool.name) {
                        Some(ToolGroupKind::Explore) => "Exploring...",
                        Some(ToolGroupKind::Edit) => "Editing...",
                        _ if tool.name == "Write" => "Editing...",
                        _ => "Running...",
                    };
                }
                RenderUnit::Search(search) if search.status() == SearchStatus::Running => {
                    return "Exploring...";
                }
                _ => {}
            }
        }
        thinking_label(self.turn_number)
    }

    pub(super) fn indicator_lines(&self) -> Vec<Line<'static>> {
        let mut lines = Vec::with_capacity(2);

        if self.state.turn_in_progress {
            lines.push(self.spinner_line());
        }

        if let Some(command) = self.pending_command {
            lines.push(self.command_line(command));
        }

        lines
    }

    fn command_line(&self, command: Command) -> Line<'static> {
        let (glyph, label) = (
            SPINNER[self.spinner],
            match command {
                Command::Clear => "starting session...",
                Command::Compact => "compacting...",
                Command::Dream => "dreaming...",
                Command::Effort(_) => "updating thinking effort...",
                Command::Fork => "forking session...",
            },
        );

        Line::from(vec![
            Span::styled(format!("{glyph} "), Style::default().fg(Color::Yellow)),
            Span::styled(label, Style::default().fg(Color::Yellow)),
            Span::styled("  input disabled", Style::default().fg(Color::DarkGray)),
        ])
    }

    /// The left end of the status line: the model name, with the thinking
    /// effort when the provider reports one.
    pub(super) fn model_line(&self) -> Line<'static> {
        let muted = Style::default().fg(Color::DarkGray);
        let mut spans = Vec::new();

        if let Some(startup) = &self.state.startup {
            spans.push(Span::raw(startup.model.clone()));
            if let Some(effort) = &startup.thinking_effort {
                spans.push(Span::styled(format!(" · {effort}"), muted));
            }
        }

        if self.state.verbose {
            if !spans.is_empty() {
                spans.push(Span::styled(" · ", muted));
            }
            spans.push(Span::styled("verbose", Style::default().fg(Color::Cyan)));
        }

        Line::from(spans)
    }

    pub(super) fn context_spans(&self) -> Vec<Span<'static>> {
        let (current, percent, remaining) = match self.state.context_tokens {
            Some(current) if self.context_window > 0 => {
                let remaining = self.context_window.saturating_sub(current);

                (
                    format_tokens(current),
                    format!(
                        "{:.1}% left",
                        remaining as f64 / self.context_window as f64 * 100.0
                    ),
                    Some(remaining as f64 / self.context_window as f64),
                )
            }
            Some(current) => (format_tokens(current), "?% left".to_owned(), None),
            None => ("?".to_owned(), "?% left".to_owned(), None),
        };
        let limit = format_tokens(self.context_window);
        let muted = Style::default().fg(Color::DarkGray);
        let mut spans = vec![Span::styled(format!("context {current}/{limit} ("), muted)];

        match remaining {
            Some(fraction) => {
                let bar = context_bar(fraction);
                // The bar and the percentage share one rainbow run so the hue
                // ramp flows on; the closing bracket is inserted after the bar
                // instead of wrapping the percentage too.
                let mut inner = rainbow_spans(&format!("{bar} {percent}"), Style::default());
                inner.insert(bar.chars().count(), Span::styled("]", muted));

                spans.push(Span::styled("[", muted));
                spans.extend(inner);
            }
            None => spans.extend(rainbow_spans(&percent, Style::default())),
        }

        spans.push(Span::styled(")", muted));

        spans.extend(self.cache_spans());

        spans
    }

    /// The session cache statistic: hit rate plus total input, output, and
    /// cache writes, all from provider-reported usage. Hidden until the first
    /// request settles with usage.
    fn cache_spans(&self) -> Vec<Span<'static>> {
        let total = self.state.session_input_tokens;
        if total == 0 {
            return Vec::new();
        }

        let muted = Style::default().fg(Color::DarkGray);
        let hits = self.state.session_cached_tokens;
        // Hundredths of a percent; whole rates stay compact (`87%`), fractional
        // ones keep both decimals (`99.15%`).
        let basis_points = hits.saturating_mul(10_000) / total;
        let percent = if basis_points.is_multiple_of(100) {
            format!("{}%", basis_points / 100)
        } else {
            format!("{}.{:02}%", basis_points / 100, basis_points % 100)
        };
        let mut spans = vec![Span::styled(" · cache ", muted)];

        spans.push(Span::styled(percent, Style::default().fg(Color::Cyan)));
        spans.push(Span::styled(
            format!(
                " · {} in · {} out",
                format_tokens(self.state.session_input_tokens),
                format_tokens(self.state.session_output_tokens),
            ),
            muted,
        ));
        if self.state.session_cache_write_tokens > 0 {
            spans.push(Span::styled(
                format!(
                    " · {} written",
                    format_tokens(self.state.session_cache_write_tokens)
                ),
                muted,
            ));
        }

        spans
    }

    pub(super) fn context_line(&self) -> Line<'static> {
        Line::from(self.context_spans()).alignment(Alignment::Right)
    }

    pub(super) fn subagents_height(&self) -> u16 {
        self.state.subagents.len().min(MAX_SUBAGENT_ROWS) as u16
    }

    pub(super) fn render_subagents(&mut self, frame: &mut Frame, area: Rect) {
        let total = self.state.subagents.len();
        if total == 0 || area.height == 0 {
            return;
        }

        let visible_rows = (area.height as usize).min(MAX_SUBAGENT_ROWS);
        let overflow = total > visible_rows;
        let shown_count = if overflow {
            visible_rows.saturating_sub(1)
        } else {
            total.min(visible_rows)
        };

        // Settled subagents stay listed so they can be resumed, but they must
        // never crowd a running one out of the capped rows. The sort is stable,
        // so creation order still holds inside each group.
        let mut ordered: Vec<usize> = (0..total).collect();
        ordered.sort_by_key(|&index| self.state.subagents[index].state != SubagentRunState::Running);

        for (idx, index) in ordered.into_iter().take(shown_count).enumerate() {
            let row = Rect {
                x: area.x,
                y: area.y + idx as u16,
                width: area.width,
                height: 1,
            };
            self.render_subagent_row(frame, row, &self.state.subagents[index]);
            self.subagent_rows.push((row, self.state.subagents[index].id.clone()));
        }

        if overflow {
            let hidden = total - shown_count;
            let row = Rect {
                x: area.x,
                y: area.y + shown_count as u16,
                width: area.width,
                height: 1,
            };
            let label = if hidden == 1 {
                "  … +1 more subagent".to_owned()
            } else {
                format!("  … +{hidden} more subagents")
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    label,
                    Style::default().fg(Color::DarkGray),
                ))),
                row,
            );
        }
    }

    fn render_subagent_row(&self, frame: &mut Frame, area: Rect, subagent: &SubagentView) {
        let status_span = self.subagent_status_span(subagent.state);
        let status_width = status_span.content.width() as u16;
        let [left, right] = Layout::horizontal([
            Constraint::Min(0),
            Constraint::Max(status_width.saturating_add(1)),
        ])
        .areas(area);

        let mut left_line = subagent_label_line(subagent);
        if self.subagents.is_some() {
            left_line.spans.push(Span::styled(
                "  · click to open",
                Style::default().fg(Color::DarkGray),
            ));
        }
        let right_line = Line::from(vec![status_span]).alignment(Alignment::Right);

        frame.render_widget(Paragraph::new(left_line), left);
        frame.render_widget(Paragraph::new(right_line), right);
    }

    /// `Completed` and `Cancelled` are reserved: the manager reports settled
    /// work as `Idle` today, but both states are part of the wire protocol and
    /// already have a row style so a future producer needs no UI change.
    fn subagent_status_span(&self, state: SubagentRunState) -> Span<'static> {
        match state {
            SubagentRunState::Running => Span::styled(
                format!("{} running...", SPINNER[self.spinner]),
                Style::default().fg(Color::Cyan),
            ),
            SubagentRunState::Idle => Span::styled("idle", Style::default().fg(Color::Green)),
            SubagentRunState::Completed => Span::styled("done", Style::default().fg(Color::Green)),
            SubagentRunState::Error => Span::styled(
                "error",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            SubagentRunState::Cancelled => {
                Span::styled("cancelled", Style::default().fg(Color::DarkGray))
            }
        }
    }
}

fn subagent_label_line(subagent: &SubagentView) -> Line<'static> {
    let muted = Style::default().fg(Color::DarkGray);
    let mut spans = vec![
        Span::styled("- ", muted),
        Span::raw(subagent.name.clone()),
    ];

    if !subagent.model.is_empty() {
        let model_tag = match &subagent.thinking_effort {
            Some(effort) if !effort.is_empty() => format!(" ({} · {effort})", subagent.model),
            _ => format!(" ({})", subagent.model),
        };
        spans.push(Span::styled(model_tag, muted));
    }

    if let Some(detail) = &subagent.detail {
        let trimmed = detail.trim();
        if !trimmed.is_empty() {
            spans.push(Span::styled(format!(" · {trimmed}"), muted));
        }
    }

    Line::from(spans)
}

/// The remaining-context bar: ten cells, the filled share as solid blocks and
/// the rest as light shades, run through the rainbow ramp as one string with
/// the percentage.
fn context_bar(fraction: f64) -> String {
    let filled = (fraction * 10.0).round() as usize;

    format!("{}{}", "█".repeat(filled), "░".repeat(10 - filled))
}

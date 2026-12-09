//! Right sidebar for model-context diagnostics.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Padding, Paragraph},
};

use crate::format_tokens;

use super::App;

const SIDEBAR_WIDTH: u16 = 38;
const MIN_MAIN_WIDTH: u16 = 62;
const BAR_WIDTH: usize = 30;
const MIN_HEIGHT: u16 = 16;

impl App {
    pub(super) fn can_show_sidebar(area: Rect) -> bool {
        area.width >= SIDEBAR_WIDTH + MIN_MAIN_WIDTH && area.height >= MIN_HEIGHT
    }

    pub(super) fn split_sidebar(&self, area: Rect) -> (Rect, Option<Rect>) {
        if !self.show_sidebar || !Self::can_show_sidebar(area) {
            return (area, None);
        }

        let [main, sidebar] = Layout::horizontal([
            Constraint::Min(MIN_MAIN_WIDTH),
            Constraint::Length(SIDEBAR_WIDTH),
        ])
        .areas(area);
        (main, Some(sidebar))
    }

    pub(super) fn render_sidebar(&self, frame: &mut Frame, area: Rect) {
        let muted = Style::default().fg(Color::DarkGray);
        let block = Block::default()
            .borders(Borders::LEFT)
            .border_style(muted)
            .padding(Padding::horizontal(2));
        let mut rows = vec![
            Line::styled("Context", Style::default().fg(Color::Cyan).bold()),
            Line::default(),
        ];

        if let Some(data) = self.state.context_breakdown {
            let categories = [
                ("System Prompt", data.system_prompt, Color::Blue),
                ("Memory", data.memory, Color::Magenta),
                ("Compartments", data.compartments, Color::Yellow),
                ("Compacted history", data.provider_compaction, Color::Yellow),
                ("Conversation", data.conversation, Color::Green),
                ("Tool history", data.tool_history, Color::Cyan),
                ("Tools + framing", data.tools_and_framing, Color::Gray),
            ];
            let total = categories.iter().fold(0_usize, |total, (_, tokens, _)| {
                total.saturating_add(*tokens)
            });
            rows.push(Line::from(format!(
                "~{} tokens in use",
                format_tokens(total)
            )));
            rows.push(Line::styled("Estimated share of context", muted));
            if total > 0 {
                let mut cumulative = 0_usize;
                let mut bar = Vec::new();
                let mut filled = 0;
                for (_, tokens, color) in categories {
                    cumulative = cumulative.saturating_add(tokens);
                    let end =
                        (BAR_WIDTH as f64 * cumulative as f64 / total as f64).round() as usize;
                    if end > filled {
                        bar.push(Span::styled(
                            "━".repeat(end - filled),
                            Style::default().fg(color),
                        ));
                        filled = end;
                    }
                }
                rows.push(Line::from(bar));
            }
            rows.push(Line::default());

            for (label, tokens, color) in categories {
                // Provider fallback compaction is different from a magic-context
                // compartment. Only show its own row when it is actually in use.
                if label == "Compacted history" && tokens == 0 {
                    continue;
                }
                let share = if total == 0 {
                    0.0
                } else {
                    100.0 * tokens as f64 / total as f64
                };
                rows.push(Line::from(vec![
                    Span::styled("■ ", Style::default().fg(color)),
                    Span::raw(format!("{label:<17}")),
                    Span::raw(format!("{:>6}", format_tokens(tokens))),
                    Span::styled(format!(" {share:>5.1}%"), muted),
                ]));
            }
        } else {
            rows.push(Line::styled("No context estimate yet", muted));
        }

        rows.push(Line::default());
        rows.push(Line::styled("Ctrl+G to hide", muted));
        frame.render_widget(Paragraph::new(rows).block(block), area);
    }
}

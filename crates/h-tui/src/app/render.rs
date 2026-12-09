//! Laying out a frame: transcript, indicator, prompt box, and status line.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::Span,
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

use super::{App, ask::render_ask};

const STATUS_HEIGHT: u16 = 1;

impl App {
    pub(super) fn render(&mut self, frame: &mut Frame) {
        self.subagent_rows.clear();
        let area = self.tabs.render_bar(frame, frame.area());
        if let Some(tab) = self.tabs.active() {
            tab.render(frame, area, self.spinner, self.chase);
            return;
        }
        let (main, sidebar) = self.split_sidebar(area);
        if let Some(sidebar) = sidebar {
            self.render_sidebar(frame, sidebar);
        }

        let indicator_height = u16::from(self.state.turn_in_progress)
            .saturating_add(u16::from(self.pending_command.is_some()));
        // A gap on each side keeps the indicator from touching either the
        // transcript above or the input box below.
        let indicator_gap = u16::from(self.state.turn_in_progress);
        let [transcript, _above_gap, indicator, _below_gap, bottom] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(indicator_gap),
            Constraint::Length(indicator_height),
            Constraint::Length(indicator_gap),
            Constraint::Length(self.bottom_height(main.width)),
        ])
        .areas(main);

        self.viewport = transcript.height;
        self.render_transcript(frame, transcript);

        if indicator_height > 0 {
            frame.render_widget(Paragraph::new(self.indicator_lines()), indicator);
        }

        let (composer_height, command_height) = self.composer_heights(main.width);
        let subagents_height = self.subagents_height();
        let [composer, command_menu, status, subagents] = Layout::vertical([
            Constraint::Length(composer_height),
            Constraint::Length(command_height),
            Constraint::Length(STATUS_HEIGHT),
            Constraint::Length(subagents_height),
        ])
        .areas(bottom);

        // The question takes the prompt box's place: answering it is the only
        // thing that moves the session forward.
        match &mut self.asking {
            Some(asking) => render_ask(frame, composer, asking),
            None => self.input.render(frame, composer),
        }

        if command_height > 0 {
            self.command_menu.render(frame, command_menu);
        }

        let context_width = self
            .context_spans()
            .iter()
            .map(|span| span.content.width())
            .sum::<usize>() as u16;
        let [left, right] =
            Layout::horizontal([Constraint::Min(0), Constraint::Max(context_width)]).areas(status);

        let mut model = self.model_line();
        if sidebar.is_none() && Self::can_show_sidebar(area) {
            model.spans.push(Span::styled(
                "  Ctrl+G Context",
                Style::default().fg(Color::DarkGray),
            ));
        }
        frame.render_widget(Paragraph::new(model), left);
        frame.render_widget(Paragraph::new(self.context_line()), right);

        if subagents_height > 0 {
            self.render_subagents(frame, subagents);
        }
    }

    fn bottom_height(&self, width: u16) -> u16 {
        let (composer, commands) = self.composer_heights(width);

        composer
            .saturating_add(commands)
            .saturating_add(STATUS_HEIGHT)
            .saturating_add(self.subagents_height())
    }

    fn composer_heights(&self, width: u16) -> (u16, u16) {
        let (composer, commands) = (
            match &self.asking {
                Some(asking) => asking.height(),
                None => self.input.height(width),
            },
            if self.asking.is_none() {
                self.command_menu.len().try_into().unwrap_or(u16::MAX)
            } else {
                0
            },
        );

        (composer, commands)
    }

    fn render_transcript(&mut self, frame: &mut Frame, area: Rect) {
        self.transcript.sync(&self.state, area.width as usize);

        let rows = self.transcript.visible(area.height as usize);

        frame.render_widget(Paragraph::new(rows.to_vec()), area);
        self.transcript.render_images(frame, area);
    }
}

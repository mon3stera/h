//! Measuring and drawing the prompt box and its text field.

use ratatui::{
    Frame,
    buffer::Buffer,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph, Widget},
};
use ratatui_textarea::CursorMove;

use super::{
    BORDER_HEIGHT, CURSOR_GUTTER_WIDTH, Input, MARKER_WIDTH, MAX_HEIGHT, MIN_HEIGHT, PROMPT_MARKER,
};

impl Input {
    /// Rows the box needs, grown to fit what has been typed and capped so it
    /// never crowds out the conversation.
    pub fn height(&self, width: u16) -> u16 {
        self.wrapped_rows(width)
            .saturating_add(self.attachment_rows(width))
            .saturating_add(BORDER_HEIGHT)
            .clamp(MIN_HEIGHT, MAX_HEIGHT)
    }

    fn wrapped_rows(&self, width: u16) -> u16 {
        let width = width
            .saturating_sub(MARKER_WIDTH + CURSOR_GUTTER_WIDTH)
            .max(1);

        if let Some((measured, rows)) = self.wrapped.get()
            && measured == width
        {
            return rows;
        }

        // Ask the textarea to lay out a clone so height uses exactly the same
        // word/glyph wrapping as the widget itself, including tabs and CJK.
        let mut area = self.area.clone();
        area.move_cursor(CursorMove::Bottom);
        area.move_cursor(CursorMove::End);

        let rect = Rect::new(0, 0, width, 1);
        let mut buffer = Buffer::empty(rect);
        (&area).render(rect, &mut buffer);

        let rows = area
            .screen_cursor()
            .row
            .saturating_add(1)
            .try_into()
            .unwrap_or(u16::MAX);
        self.wrapped.set(Some((width, rows)));

        rows
    }

    pub fn render(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default()
            .borders(Borders::TOP | Borders::BOTTOM)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray));
        let inner = block.inner(area);

        frame.render_widget(block, area);

        let attachment_height = self
            .attachment_rows(area.width)
            .min(inner.height.saturating_sub(1));
        let [text, attachments] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(attachment_height)])
                .areas(inner);

        self.render_text(frame, text);
        self.render_attachments(frame, attachments);
    }

    fn render_text(&self, frame: &mut Frame, area: Rect) {
        // The marker sits beside the field rather than inside it, so it stays put
        // as the text scrolls and never lands in what gets submitted.
        let [marker, field, cursor_gutter] = Layout::horizontal([
            Constraint::Length(MARKER_WIDTH),
            Constraint::Min(0),
            Constraint::Length(CURSOR_GUTTER_WIDTH),
        ])
        .areas(area);

        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                PROMPT_MARKER,
                Style::default().fg(Color::Cyan),
            ))),
            marker,
        );
        frame.render_widget(&self.area, field);

        self.render_cursor_gutter(frame, field, cursor_gutter);
    }

    /// Draws the synthetic end-of-line cursor that the textarea clips when it
    /// lands immediately beyond the field's final column.
    fn render_cursor_gutter(&self, frame: &mut Frame, field: Rect, gutter: Rect) {
        let cursor = self.area.screen_cursor();
        let cursor_row = cursor.row.try_into().unwrap_or(u16::MAX);
        let scroll_top = next_scroll_top(self.scroll_top.get(), cursor_row, field.height);

        self.scroll_top.set(scroll_top);

        if cursor.col != field.width as usize {
            return;
        }

        let row = cursor_row.saturating_sub(scroll_top);
        if row >= gutter.height {
            return;
        }

        let area = Rect::new(gutter.x, gutter.y.saturating_add(row), gutter.width, 1);
        frame.render_widget(
            Paragraph::new(Span::styled(" ", self.area.cursor_style())),
            area,
        );
    }
}

/// Mirrors the textarea's viewport rule to place a cursor in the gutter.
fn next_scroll_top(previous: u16, cursor: u16, height: u16) -> u16 {
    if cursor < previous {
        cursor
    } else if previous.saturating_add(height) <= cursor {
        cursor.saturating_add(1).saturating_sub(height)
    } else {
        previous
    }
}

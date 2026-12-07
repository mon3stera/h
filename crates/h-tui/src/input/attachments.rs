//! Image attachments: adding and removing them, and the thumbnail bar.

use h_core::input::Image as InputImage;

use ratatui::{
    Frame,
    crossterm::event::{MouseButton, MouseEvent, MouseEventKind},
    layout::{Alignment, Constraint, Layout, Rect, Size},
    style::{Color, Style},
    text::Span,
    widgets::{Block, Paragraph},
};
use ratatui_image::{Image as ImageWidget, Resize, picker::Picker, protocol::Protocol};
use unicode_width::UnicodeWidthStr;

use super::{
    ATTACHMENT_GAP, ATTACHMENT_HEIGHT, Attachment, CURSOR_GUTTER_WIDTH, Focus, Input, MARKER_WIDTH,
    THUMBNAIL_HEIGHT, THUMBNAIL_WIDTH, Tile,
};

impl Input {
    pub(crate) fn add_image(&mut self, image: InputImage) {
        let thumbnail = match thumbnail(&self.picker, &image) {
            Ok(thumbnail) => Some(thumbnail),
            Err(error) => {
                tracing::warn!(
                    event = "ui.image_thumbnail.prepare_failed",
                    media_type = image.media_type(),
                    width = image.width(),
                    height = image.height(),
                    error = error.to_string(),
                );

                None
            }
        };

        self.images.push(Attachment { image, thumbnail });
    }

    pub(crate) fn has_images(&self) -> bool {
        !self.images.is_empty()
    }

    pub(crate) fn attachments_focused(&self) -> bool {
        matches!(self.focus, Focus::Image(_))
    }

    pub(crate) fn handle_mouse(&mut self, mouse: MouseEvent) -> bool {
        if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
            return false;
        }

        let index = self
            .close_areas
            .borrow()
            .iter()
            .find(|(area, _)| {
                mouse.column >= area.x
                    && mouse.column < area.x.saturating_add(area.width)
                    && mouse.row >= area.y
                    && mouse.row < area.y.saturating_add(area.height)
            })
            .map(|(_, index)| *index);

        let Some(index) = index else {
            return false;
        };

        self.remove_image(index);
        true
    }

    pub(super) fn remove_image(&mut self, index: usize) {
        if index >= self.images.len() {
            self.focus = Focus::Text;

            return;
        }

        self.images.remove(index);
        self.focus = if self.images.is_empty() {
            Focus::Text
        } else {
            Focus::Image(index.min(self.images.len() - 1))
        };
    }

    pub(super) fn attachment_rows(&self, _width: u16) -> u16 {
        if self.images.is_empty() {
            0
        } else {
            ATTACHMENT_HEIGHT
        }
    }

    pub(super) fn render_attachments(&self, frame: &mut Frame, area: Rect) {
        self.close_areas.borrow_mut().clear();

        if area.is_empty() {
            return;
        }

        let [_marker, field, _gutter] = Layout::horizontal([
            Constraint::Length(MARKER_WIDTH),
            Constraint::Min(0),
            Constraint::Length(CURSOR_GUTTER_WIDTH),
        ])
        .areas(area);

        let focus = match self.focus {
            Focus::Image(index) => index,
            Focus::Text => self.images.len().saturating_sub(1),
        };

        for tile in tiles(field.width, self.images.len(), focus) {
            let area = Rect::new(
                field.x.saturating_add(tile.x),
                field.y,
                tile.width.min(field.width.saturating_sub(tile.x)),
                field.height.min(ATTACHMENT_HEIGHT),
            );
            let [preview, label] =
                Layout::vertical([Constraint::Length(THUMBNAIL_HEIGHT), Constraint::Length(1)])
                    .areas(area);

            self.render_thumbnail(frame, preview, &self.images[tile.index]);

            let selected = self.focus == Focus::Image(tile.index);
            let style = if selected {
                Style::default().fg(Color::Black).bg(Color::Cyan)
            } else {
                Style::default().fg(Color::Cyan)
            };
            let text = format!("[Image {} ×]", tile.index + 1);
            let text_width = UnicodeWidthStr::width(text.as_str())
                .try_into()
                .unwrap_or(u16::MAX);

            frame.render_widget(
                Paragraph::new(Span::styled(text, style)).alignment(Alignment::Center),
                label,
            );

            let text_x = label
                .x
                .saturating_add(label.width.saturating_sub(text_width) / 2);
            let close_x = text_x.saturating_add(text_width.saturating_sub(2));
            if close_x < label.x.saturating_add(label.width) {
                self.close_areas
                    .borrow_mut()
                    .push((Rect::new(close_x, label.y, 1, 1), tile.index));
            }
        }
    }

    fn render_thumbnail(&self, frame: &mut Frame, area: Rect, attachment: &Attachment) {
        frame.render_widget(
            Block::default().style(Style::default().bg(Color::Rgb(24, 24, 24))),
            area,
        );

        let Some(thumbnail) = &attachment.thumbnail else {
            frame.render_widget(
                Paragraph::new("preview unavailable")
                    .alignment(Alignment::Center)
                    .style(Style::default().fg(Color::DarkGray)),
                area,
            );

            return;
        };
        let size = thumbnail.size();
        let image = Rect::new(
            area.x
                .saturating_add(area.width.saturating_sub(size.width) / 2),
            area.y
                .saturating_add(area.height.saturating_sub(size.height) / 2),
            size.width.min(area.width),
            size.height.min(area.height),
        );

        if thumbnail.needs_placeholder(image).is_some() {
            frame.render_widget(
                Paragraph::new("[Image]")
                    .alignment(Alignment::Center)
                    .style(Style::default().fg(Color::DarkGray)),
                area,
            );

            return;
        }

        frame.render_widget(ImageWidget::new(thumbnail), image);
    }
}

pub(super) fn tiles(width: u16, count: usize, focus: usize) -> Vec<Tile> {
    if width == 0 || count == 0 {
        return Vec::new();
    }

    let stride = THUMBNAIL_WIDTH.saturating_add(ATTACHMENT_GAP);
    let capacity = usize::from(
        width
            .saturating_add(ATTACHMENT_GAP)
            .checked_div(stride)
            .unwrap_or(0)
            .max(1),
    );
    let visible = count.min(capacity);
    let focus = focus.min(count - 1);
    let start = focus.saturating_sub(visible / 2).min(count - visible);

    (start..start + visible)
        .enumerate()
        .map(|(offset, index)| {
            let x = u16::try_from(offset)
                .unwrap_or(u16::MAX)
                .saturating_mul(stride);

            Tile {
                index,
                x,
                width: THUMBNAIL_WIDTH.min(width.saturating_sub(x)),
            }
        })
        .collect()
}

fn thumbnail(picker: &Picker, image: &InputImage) -> anyhow::Result<Protocol> {
    let image = image::load_from_memory(&image.bytes())?;
    let thumbnail = picker.new_protocol(
        image,
        Size::new(THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT),
        Resize::Fit(None),
    )?;

    Ok(thumbnail)
}

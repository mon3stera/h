use std::cell::{Cell, RefCell};

use h_core::input::{Image as InputImage, UserInput};

use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::Rect,
    style::Style,
};
use ratatui_image::{picker::Picker, protocol::Protocol};
use ratatui_textarea::{CursorMove, TextArea, WrapMode};

mod attachments;
mod history;
mod render;

#[cfg(test)]
mod tests;

const PROMPT_MARKER: &str = "❯ ";
const MARKER_WIDTH: u16 = 2;
/// Kept empty so the cursor remains visible when text fills a visual line.
const CURSOR_GUTTER_WIDTH: u16 = 1;

const MIN_HEIGHT: u16 = 3;
const MAX_HEIGHT: u16 = 10;
/// The top and bottom rules.
const BORDER_HEIGHT: u16 = 2;
const ATTACHMENT_GAP: u16 = 2;
const THUMBNAIL_WIDTH: u16 = 12;
const THUMBNAIL_HEIGHT: u16 = 5;
const ATTACHMENT_HEIGHT: u16 = THUMBNAIL_HEIGHT + 1;

use history::Direction::{Newer, Older};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Focus {
    #[default]
    Text,
    Image(usize),
}

struct Tile {
    index: usize,
    x: u16,
    width: u16,
}

struct Attachment {
    image: InputImage,
    thumbnail: Option<Protocol>,
}

/// The prompt box.
///
/// A bare Enter inserts a newline; submitting takes a modified one. Ctrl+Enter
/// and Cmd+Enter (`SUPER`/`META`) reach us over the kitty keyboard protocol —
/// without it, terminals send a plain carriage return for them,
/// indistinguishable from Enter. Alt+Enter arrives as an ESC-prefixed return,
/// which nearly every terminal sends.
pub struct Input {
    area: TextArea<'static>,
    images: Vec<Attachment>,
    picker: Picker,
    focus: Focus,
    /// Prompts already sent, oldest first.
    history: Vec<String>,
    /// Which entry the box is showing. `None` means it is showing the draft.
    recalled: Option<usize>,
    /// The unsent text set aside while browsing, so leaving the history returns
    /// whatever was half-typed.
    draft: String,
    /// Field width and the wrapped rows measured for it.
    wrapped: Cell<Option<(u16, u16)>>,
    /// First visual row shown by the textarea on its last render.
    scroll_top: Cell<u16>,
    /// Close-button hit boxes from the latest render.
    close_areas: RefCell<Vec<(Rect, usize)>>,
}

impl Default for Input {
    fn default() -> Self {
        Self::new(Picker::halfblocks())
    }
}

impl Input {
    pub(crate) fn new(picker: Picker) -> Self {
        let mut area = TextArea::default();

        area.set_cursor_line_style(Style::default());
        area.set_wrap_mode(WrapMode::WordOrGlyph);

        Self {
            area,
            images: Vec::new(),
            picker,
            focus: Focus::Text,
            history: Vec::new(),
            recalled: None,
            draft: String::new(),
            wrapped: Cell::new(None),
            scroll_top: Cell::new(0),
            close_areas: RefCell::new(Vec::new()),
        }
    }

    /// Takes a key. A submitted prompt is handed back and the box is cleared.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<UserInput> {
        if key.kind == KeyEventKind::Release {
            return None;
        }

        if Self::is_submit_key(key) {
            return self.take();
        }

        if let Focus::Image(index) = self.focus {
            match key.code {
                KeyCode::Left => self.focus = Focus::Image(index.saturating_sub(1)),
                KeyCode::Right => {
                    self.focus = Focus::Image((index + 1).min(self.images.len() - 1));
                }
                KeyCode::Backspace | KeyCode::Delete => self.remove_image(index),
                KeyCode::Esc | KeyCode::Tab => self.focus = Focus::Text,
                _ => {}
            }

            return None;
        }

        if matches!(key.code, KeyCode::BackTab)
            || key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT)
        {
            if !self.images.is_empty() {
                self.focus = Focus::Image(0);
            }

            return None;
        }

        if key.code == KeyCode::Backspace && self.text().is_empty() && !self.images.is_empty() {
            self.images.pop();

            return None;
        }

        // Arrows reach the history only from the edges of the text, so a
        // multi-line or soft-wrapped prompt can still be moved around in.
        match key.code {
            KeyCode::Up if self.cursor_at_top() => return self.recall(Older),
            KeyCode::Down if self.cursor_at_bottom() => {
                return self.recall(Newer);
            }
            _ => {}
        }

        if self.area.input(key) {
            self.wrapped.set(None);
        }

        None
    }

    pub(crate) fn is_submit_key(key: KeyEvent) -> bool {
        key.code == KeyCode::Enter && key.modifiers.intersects(
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
        )
    }

    pub(crate) fn empty_sibling(&self) -> Self {
        Self::new(self.picker.clone())
    }

    pub(crate) fn current(&self) -> UserInput {
        UserInput::from_text_and_images(
            self.text(),
            self.images.iter().map(|attachment| attachment.image.clone()).collect(),
        )
    }

    fn cursor_at_top(&self) -> bool {
        self.area.screen_cursor().row == 0
    }

    fn cursor_at_bottom(&self) -> bool {
        let row = self.area.screen_cursor().row;
        let mut end = self.area.clone();

        end.move_cursor(CursorMove::Bottom);
        end.move_cursor(CursorMove::End);

        row == end.screen_cursor().row
    }

    pub(crate) fn take(&mut self) -> Option<UserInput> {
        let (text, images) = (
            self.area.lines().join("\n"),
            std::mem::take(&mut self.images)
                .into_iter()
                .map(|attachment| attachment.image)
                .collect(),
        );
        let input = UserInput::from_text_and_images(text.clone(), images);

        if input.is_empty() {
            return None;
        }

        if !text.trim().is_empty() && h_core::command::btw_argument(&text).is_none() {
            self.remember(text);
        }
        self.show("");
        self.focus = Focus::Text;
        self.recalled = None;
        self.draft.clear();
        self.close_areas.borrow_mut().clear();

        Some(input)
    }

    /// Replaces the box with `text`, cursor at the end so typing continues it.
    fn show(&mut self, text: &str) {
        self.area.select_all();
        self.area.cut();
        self.area.insert_str(text);
        self.area.move_cursor(CursorMove::Bottom);
        self.area.move_cursor(CursorMove::End);
        self.wrapped.set(None);
    }

    /// Replaces the current input without filing it in prompt history.
    pub(crate) fn replace(&mut self, text: &str) {
        self.show(text);
    }

    pub(crate) fn insert_text(&mut self, text: &str) {
        self.area.insert_str(text);
        self.wrapped.set(None);
    }

    /// Clears the draft and recall entries for a newly started session.
    pub(crate) fn reset(&mut self) {
        self.show("");
        self.history.clear();
        self.images.clear();
        self.focus = Focus::Text;
        self.recalled = None;
        self.draft.clear();
        self.close_areas.borrow_mut().clear();
    }

    /// What the box currently holds.
    pub fn text(&self) -> String {
        self.area.lines().join("\n")
    }
}

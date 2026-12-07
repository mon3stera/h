//! Prompt history: filing sent prompts and recalling them with the arrows.

use h_core::input::UserInput;

use super::Input;

/// Prompts kept for recall. Old enough entries are not worth the memory.
pub(super) const HISTORY_LIMIT: usize = 200;

use Direction::{Newer, Older};

/// Which way through the history an arrow is asking to go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    Older,
    Newer,
}

impl Input {
    /// Fills the history from a resumed session, so what was asked before can be
    /// recalled as if it had just been typed.
    pub fn seed(&mut self, prompts: impl IntoIterator<Item = String>) {
        for prompt in prompts {
            self.remember(prompt);
        }
    }

    /// Files a sent prompt, skipping a repeat of the newest so holding one key
    /// does not fill the history with it.
    pub(super) fn remember(&mut self, prompt: String) {
        if self.history.last() == Some(&prompt) {
            return;
        }

        if self.history.len() >= HISTORY_LIMIT {
            self.history.remove(0);
        }

        self.history.push(prompt);
    }

    /// Steps through the history, stashing the draft on the way in and putting
    /// it back on the way out.
    pub(super) fn recall(&mut self, direction: Direction) -> Option<UserInput> {
        let target = match (direction, self.recalled) {
            (Older, None) => {
                self.draft = self.area.lines().join("\n");
                self.history.len().checked_sub(1)
            }
            // Already at the oldest; stay rather than wrap around.
            (Older, Some(index)) => Some(index.saturating_sub(1)),
            (Newer, None) => None,
            (Newer, Some(index)) => Some(index + 1),
        };

        match target.filter(|index| *index < self.history.len()) {
            Some(index) => {
                self.recalled = Some(index);
                let entry = self.history[index].clone();
                self.show(&entry);
            }
            None if self.recalled.is_some() && direction == Newer => {
                // Past the newest entry is the draft again.
                self.recalled = None;
                let draft = std::mem::take(&mut self.draft);
                self.show(&draft);
            }
            None => {}
        }

        None
    }
}

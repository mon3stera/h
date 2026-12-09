//! Plain-text terminal previews. Apply common progress redraw controls before
//! discarding escape sequences; never pass terminal controls through to the UI.
//! This models a log with a cursor, not terminal wrapping or a full TUI screen.

use std::collections::VecDeque;

use vte::{Params, Parser, Perform};

use crate::tool::ToolProgress;

// A cursor jump alone must not force us to fill arbitrarily many columns.
const MAX_CURSOR_COLUMN: usize = 4096;

pub(super) struct TerminalOutput {
    parser: Parser,
    screen: Screen,
}

impl TerminalOutput {
    pub(super) fn new(max_lines: usize) -> Self {
        Self {
            parser: Parser::new(),
            screen: Screen {
                rows: VecDeque::from([Vec::new()]),
                // One extra row accounts for the empty row after a newline.
                capacity: max_lines.max(1).saturating_add(1),
                row: 0,
                column: 0,
                omitted: 0,
                has_output: false,
            },
        }
    }

    pub(super) fn push_bytes(&mut self, bytes: &[u8]) {
        // Keep the parser alive across reads: either a control sequence or a
        // UTF-8 character can be split across chunks.
        self.parser.advance(&mut self.screen, bytes);
    }

    pub(super) fn snapshot(&self, max_lines: usize) -> Option<ToolProgress> {
        let screen = &self.screen;
        if !screen.has_output {
            return None;
        }

        let end = screen.rows.len() - usize::from(screen.rows.back().unwrap().is_empty());
        let start = end.saturating_sub(max_lines);
        Some(ToolProgress::Output {
            content: screen.text(start..end),
            omitted_lines: screen.omitted.saturating_add(start),
        })
    }

    pub(super) fn into_text(self) -> String {
        self.screen.text(..)
    }
}

pub(super) fn plain_text(bytes: &[u8]) -> String {
    let mut output = TerminalOutput::new(usize::MAX);
    output.push_bytes(bytes);
    output.into_text()
}

struct Screen {
    rows: VecDeque<Vec<char>>,
    capacity: usize,
    row: usize,
    column: usize,
    omitted: usize,
    has_output: bool,
}

impl Screen {
    fn text(&self, range: impl std::ops::RangeBounds<usize>) -> String {
        let mut text = String::new();
        for (index, line) in self.rows.range(range).enumerate() {
            if index > 0 {
                text.push('\n');
            }
            text.extend(line);
        }
        text
    }

    fn newline(&mut self) {
        self.has_output = true;
        self.column = 0;
        if self.row + 1 < self.rows.len() {
            self.row += 1;
        } else if self.rows.len() == self.capacity {
            self.rows.pop_front();
            self.rows.push_back(Vec::new());
            self.omitted = self.omitted.saturating_add(1);
        } else {
            self.rows.push_back(Vec::new());
            self.row += 1;
        }
    }

    fn erase_line(&mut self, mode: u16) {
        let line = &mut self.rows[self.row];
        match mode {
            0 => line.truncate(self.column),
            1 => {
                let end = self.column.saturating_add(1).min(line.len());
                if end == line.len() {
                    line.clear();
                } else {
                    line[..end].fill(' ');
                }
            }
            2 => line.clear(),
            _ => {}
        }
    }
}

impl Perform for Screen {
    fn print(&mut self, character: char) {
        self.has_output = true;
        let line = &mut self.rows[self.row];
        if self.column < line.len() {
            line[self.column] = character;
        } else {
            line.resize(self.column, ' ');
            line.push(character);
        }
        self.column += 1;
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\r' => self.column = 0,
            b'\n' => self.newline(),
            b'\x08' => self.column = self.column.saturating_sub(1),
            b'\t' => self.column = self.column.saturating_add(8 - self.column % 8),
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore || !intermediates.is_empty() {
            return;
        }

        let param = params
            .iter()
            .next()
            .and_then(|p| p.first())
            .copied()
            .unwrap_or(0);
        let count = usize::from(param.max(1));
        match action {
            'A' | 'F' => {
                self.row = self.row.saturating_sub(count);
                if action == 'F' {
                    self.column = 0;
                }
            }
            'B' | 'E' => {
                self.row = self.row.saturating_add(count).min(self.rows.len() - 1);
                if action == 'E' {
                    self.column = 0;
                }
            }
            'C' => self.column += count.min(MAX_CURSOR_COLUMN.saturating_sub(self.column)),
            'D' => self.column = self.column.saturating_sub(count),
            'G' => self.column = (count - 1).min(MAX_CURSOR_COLUMN),
            'K' => self.erase_line(param),
            'J' if param == 0 => {
                self.erase_line(0);
                self.rows.truncate(self.row + 1);
            }
            _ => {}
        }
    }
}

//! Tests for the conversation view, sharing an app on a test terminal.

use ratatui::{
    Terminal,
    backend::TestBackend,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
};
use tokio::sync::mpsc;

use super::*;

mod ask;
mod keys;
mod status;
mod tabs;
mod view;

fn app_with_size(width: u16, height: u16) -> (App, Terminal<TestBackend>) {
    (
        App {
            context_window: 200_000,
            ..App::default()
        },
        Terminal::new(TestBackend::new(width, height)).unwrap(),
    )
}

fn drawn(app: &mut App, terminal: &mut Terminal<TestBackend>) -> Vec<String> {
    terminal.draw(|frame| app.render(frame)).unwrap();

    let width = terminal.backend().buffer().area.width as usize;

    terminal
        .backend()
        .buffer()
        .content()
        .chunks(width)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .map(|row| row.trim_end().to_owned())
        .collect()
}

fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

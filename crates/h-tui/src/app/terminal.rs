//! Taking over the terminal for the conversation view and handing it back.

use std::{io::stdout, panic};

use ratatui::{
    DefaultTerminal,
    crossterm::{
        event::{
            DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        },
        execute,
    },
};
use ratatui_image::picker::Picker;

/// Takes over the terminal, including the mouse so the wheel reaches us.
///
/// Capturing the mouse also takes the terminal's own selection, which most
/// terminals hand back while Shift is held.
pub(super) fn enter() -> anyhow::Result<(DefaultTerminal, Picker)> {
    let terminal = ratatui::init();
    let picker = match Picker::from_query_stdio() {
        Ok(picker) => picker,
        Err(error) => {
            tracing::warn!(
                event = "ui.image_protocol.detect_failed",
                error = error.to_string(),
            );

            Picker::halfblocks()
        }
    };

    tracing::info!(
        event = "ui.image_protocol.selected",
        protocol = ?picker.protocol_type(),
    );

    execute!(stdout(), EnableMouseCapture, EnableBracketedPaste)?;

    // `ratatui::init` installs a hook that puts the screen back, but it knows
    // nothing about mouse capture; a panic would otherwise leave the terminal
    // reporting every mouse move as escape codes.
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let _ = execute!(stdout(), DisableBracketedPaste, DisableMouseCapture);
        previous(info);
    }));

    Ok((terminal, picker))
}

pub(super) fn leave() {
    let _ = execute!(stdout(), DisableBracketedPaste, DisableMouseCapture);
    ratatui::restore();
}

//! Taking over the terminal for the conversation view and handing it back.

use std::{
    io::stdout,
    panic,
    sync::atomic::{AtomicBool, Ordering},
};

use ratatui::{
    DefaultTerminal,
    crossterm::{
        event::{
            DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
            KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
        },
        execute,
        terminal::supports_keyboard_enhancement,
    },
};
use ratatui_image::picker::Picker;

static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);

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

    let keyboard_enhanced = matches!(supports_keyboard_enhancement(), Ok(true));
    KEYBOARD_ENHANCED.store(keyboard_enhanced, Ordering::Relaxed);

    execute!(stdout(), EnableMouseCapture, EnableBracketedPaste)?;
    if keyboard_enhanced {
        let _ = execute!(
            stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }

    // `ratatui::init` installs a hook that puts the screen back, but it knows
    // nothing about mouse capture or keyboard enhancement; a panic would
    // otherwise leave the terminal reporting every mouse move as escape codes.
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        if KEYBOARD_ENHANCED.swap(false, Ordering::Relaxed) {
            let _ = execute!(stdout(), PopKeyboardEnhancementFlags);
        }
        let _ = execute!(stdout(), DisableBracketedPaste, DisableMouseCapture);
        previous(info);
    }));

    Ok((terminal, picker))
}

pub(super) fn leave() {
    if KEYBOARD_ENHANCED.swap(false, Ordering::Relaxed) {
        let _ = execute!(stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = execute!(stdout(), DisableBracketedPaste, DisableMouseCapture);
    ratatui::restore();
}

//! Tests for the prompt box.

use ratatui::{
    buffer::Buffer,
    crossterm::event::{MouseButton, MouseEvent, MouseEventKind},
    style::Color,
    widgets::Widget,
};

use super::{attachments::tiles, history::HISTORY_LIMIT, *};

const TEST_WIDTH: u16 = 40;

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn type_text(input: &mut Input, text: &str) {
    for character in text.chars() {
        input.handle_key(press(KeyCode::Char(character)));
    }
}

fn image() -> InputImage {
    InputImage::new("image/png", [1, 2, 3], 32, 32).unwrap()
}

fn renderable_image() -> InputImage {
    use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

    const WIDTH: u32 = 120;
    const HEIGHT: u32 = 100;

    let mut rgba = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
    for y in 0..HEIGHT {
        let color = if y < HEIGHT / 2 {
            [255, 0, 0, 255]
        } else {
            [0, 0, 255, 255]
        };

        for _ in 0..WIDTH {
            rgba.extend_from_slice(&color);
        }
    }

    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&rgba, WIDTH, HEIGHT, ExtendedColorType::Rgba8)
        .unwrap();

    InputImage::new("image/png", png, WIDTH, HEIGHT).unwrap()
}

#[test]
fn a_bare_enter_inserts_a_newline_instead_of_submitting() {
    let mut input = Input::default();

    type_text(&mut input, "one");
    assert_eq!(input.handle_key(press(KeyCode::Enter)), None);
    type_text(&mut input, "two");

    assert_eq!(
        input
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT))
            .map(|input| input.text()),
        Some("one\ntwo".to_owned())
    );
}

#[test]
fn either_modifier_submits() {
    for modifier in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
        let mut input = Input::default();
        type_text(&mut input, "hi");

        assert_eq!(
            input
                .handle_key(KeyEvent::new(KeyCode::Enter, modifier))
                .map(|input| input.text()),
            Some("hi".to_owned()),
            "{modifier:?} should submit"
        );
    }
}

#[test]
fn submitting_clears_the_box() {
    let mut input = Input::default();

    type_text(&mut input, "hi");
    input.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));

    assert_eq!(input.height(TEST_WIDTH), MIN_HEIGHT);
    assert_eq!(
        input.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
        None,
        "nothing is left to submit"
    );
}

#[test]
fn command_enter_submits_the_prompt() {
    for modifier in [KeyModifiers::SUPER, KeyModifiers::META] {
        let mut input = Input::default();
        type_text(&mut input, "hello");

        let submitted = input
            .handle_key(KeyEvent::new(KeyCode::Enter, modifier))
            .expect("Cmd+Enter should submit");
        assert_eq!(submitted.text(), "hello");
    }
}

#[test]
fn a_blank_box_submits_nothing() {
    let mut input = Input::default();

    type_text(&mut input, "   ");

    assert_eq!(
        input.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
        None
    );
}

#[test]
fn an_image_can_be_submitted_without_text() {
    let mut input = Input::default();
    input.add_image(image());

    let submitted = input
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT))
        .unwrap();

    assert_eq!(submitted.text(), "");
    assert_eq!(submitted.image_count(), 1);
    assert!(!input.has_images());
}

#[test]
fn backspace_on_empty_text_removes_the_last_image() {
    let mut input = Input::default();
    input.add_image(image());
    input.add_image(image());

    input.handle_key(press(KeyCode::Backspace));

    assert_eq!(input.take().unwrap().image_count(), 1);
}

#[test]
fn attachment_focus_selects_and_deletes_images() {
    let mut input = Input::default();
    input.add_image(image());
    input.add_image(image());

    input.handle_key(press(KeyCode::BackTab));
    assert_eq!(input.focus, Focus::Image(0));

    input.handle_key(press(KeyCode::Right));
    assert_eq!(input.focus, Focus::Image(1));

    input.handle_key(press(KeyCode::Delete));
    assert_eq!(input.focus, Focus::Image(0));
    assert_eq!(input.take().unwrap().image_count(), 1);
}

#[test]
fn escape_returns_attachment_focus_to_text() {
    let mut input = Input::default();
    input.add_image(image());

    input.handle_key(press(KeyCode::BackTab));
    input.handle_key(press(KeyCode::Esc));
    type_text(&mut input, "describe");

    let submitted = input.take().unwrap();
    assert_eq!(submitted.text(), "describe");
    assert_eq!(submitted.image_count(), 1);
}

#[test]
fn rendered_close_button_removes_its_image() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut input = Input::default();
    input.add_image(image());
    input.add_image(image());
    let height = input.height(TEST_WIDTH);
    let mut terminal = Terminal::new(TestBackend::new(TEST_WIDTH, height)).unwrap();

    terminal
        .draw(|frame| input.render(frame, frame.area()))
        .unwrap();

    let close = input.close_areas.borrow()[0].0;
    let removed = input.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: close.x,
        row: close.y,
        modifiers: KeyModifiers::NONE,
    });

    assert!(removed);
    assert_eq!(input.take().unwrap().image_count(), 1);
}

#[test]
fn attachment_bar_renders_a_thumbnail_and_label() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut input = Input::default();
    input.add_image(renderable_image());
    let height = input.height(TEST_WIDTH);
    let mut terminal = Terminal::new(TestBackend::new(TEST_WIDTH, height)).unwrap();

    terminal
        .draw(|frame| input.render(frame, frame.area()))
        .unwrap();

    let buffer = terminal.backend().buffer();
    let rendered_image = buffer.content().iter().any(|cell| {
        matches!(
            (cell.fg, cell.bg),
            (
                Color::Rgb(255, 0, 0) | Color::Rgb(0, 0, 255),
                Color::Rgb(255, 0, 0) | Color::Rgb(0, 0, 255)
            )
        )
    });
    let rendered_label = buffer
        .content()
        .chunks(TEST_WIDTH as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .any(|row| row.contains("[Image 1 ×]"));

    assert!(rendered_image);
    assert!(rendered_label);
    assert_eq!(height, 1 + ATTACHMENT_HEIGHT + BORDER_HEIGHT);
}

#[test]
fn attachment_tiles_window_around_the_focus() {
    assert_eq!(
        tiles(THUMBNAIL_WIDTH * 2 + ATTACHMENT_GAP, 4, 0)
            .iter()
            .map(|tile| tile.index)
            .collect::<Vec<_>>(),
        [0, 1]
    );
    assert_eq!(
        tiles(THUMBNAIL_WIDTH * 2 + ATTACHMENT_GAP, 4, 3)
            .iter()
            .map(|tile| tile.index)
            .collect::<Vec<_>>(),
        [2, 3]
    );
    assert_eq!(
        tiles(THUMBNAIL_WIDTH * 3 + ATTACHMENT_GAP * 2, 5, 2)
            .iter()
            .map(|tile| tile.index)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
}

#[test]
fn attachment_bar_survives_a_terminal_narrower_than_a_thumbnail() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut input = Input::default();
    input.add_image(renderable_image());
    let height = input.height(6);
    let mut terminal = Terminal::new(TestBackend::new(6, height)).unwrap();

    terminal
        .draw(|frame| input.render(frame, frame.area()))
        .unwrap();

    assert_eq!(tiles(3, 1, 0)[0].width, 3);
}

#[test]
fn the_box_grows_with_the_text_and_then_stops() {
    let mut input = Input::default();

    assert_eq!(input.height(TEST_WIDTH), MIN_HEIGHT);

    for _ in 0..3 {
        input.handle_key(press(KeyCode::Enter));
    }
    assert_eq!(input.height(TEST_WIDTH), 4 + BORDER_HEIGHT);

    for _ in 0..40 {
        input.handle_key(press(KeyCode::Enter));
    }
    assert_eq!(
        input.height(TEST_WIDTH),
        MAX_HEIGHT,
        "capped so the log stays visible"
    );
}

#[test]
fn a_long_logical_line_wraps_and_grows_the_box() {
    let mut input = Input::default();

    type_text(&mut input, "abcdefghijk");

    assert_eq!(input.area.wrap_mode(), WrapMode::WordOrGlyph);
    assert_eq!(input.height(12), 2 + BORDER_HEIGHT);
}

#[test]
fn wrapped_height_uses_terminal_width_for_cjk() {
    let mut input = Input::default();

    type_text(&mut input, "中文测试");

    // Seven columns leave four for text after the marker and cursor gutter:
    // two CJK glyphs per visual row.
    assert_eq!(input.height(7), 2 + BORDER_HEIGHT);
}

#[test]
fn a_full_visual_line_keeps_the_cursor_visible() {
    use ratatui::{Terminal, backend::TestBackend, style::Modifier};

    let mut input = Input::default();

    // Ten columns leave seven for text and one for the cursor.
    type_text(&mut input, "abcdefg");
    assert_eq!(input.height(10), MIN_HEIGHT);

    let mut terminal = Terminal::new(TestBackend::new(10, MIN_HEIGHT)).unwrap();
    terminal
        .draw(|frame| input.render(frame, frame.area()))
        .unwrap();

    let cursor = &terminal.backend().buffer()[(9, 1)];
    assert!(cursor.modifier.contains(Modifier::REVERSED));

    type_text(&mut input, "h");
    assert_eq!(
        input.height(10),
        2 + BORDER_HEIGHT,
        "text wraps before consuming the cursor column"
    );
}

fn submit(input: &mut Input) -> Option<String> {
    input
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT))
        .map(|input| input.text())
}

fn send(input: &mut Input, prompt: &str) {
    type_text(input, prompt);
    submit(input);
}

#[test]
fn up_recalls_the_last_prompt() {
    let mut input = Input::default();

    send(&mut input, "first");
    input.handle_key(press(KeyCode::Up));

    assert_eq!(input.text(), "first");
}

#[test]
fn up_moves_inside_a_soft_wrapped_line_before_recalling_history() {
    let mut input = Input::default();

    send(&mut input, "history");
    type_text(&mut input, "abcdefghijk");

    let rect = Rect::new(0, 0, 10, 2);
    let mut buffer = Buffer::empty(rect);
    (&input.area).render(rect, &mut buffer);

    assert_eq!(input.area.screen_cursor().row, 1);

    input.handle_key(press(KeyCode::Up));

    assert_eq!(input.text(), "abcdefghijk");
    assert_eq!(input.area.screen_cursor().row, 0);
}

#[test]
fn up_walks_further_back_and_down_walks_forward() {
    let mut input = Input::default();

    send(&mut input, "oldest");
    send(&mut input, "middle");
    send(&mut input, "newest");

    input.handle_key(press(KeyCode::Up));
    assert_eq!(input.text(), "newest");

    input.handle_key(press(KeyCode::Up));
    input.handle_key(press(KeyCode::Up));
    assert_eq!(input.text(), "oldest");

    input.handle_key(press(KeyCode::Down));
    assert_eq!(input.text(), "middle");
}

#[test]
fn the_oldest_entry_is_the_end_of_the_road() {
    let mut input = Input::default();

    send(&mut input, "only");
    for _ in 0..5 {
        input.handle_key(press(KeyCode::Up));
    }

    assert_eq!(input.text(), "only", "it should not wrap around");
}

#[test]
fn coming_back_past_the_newest_restores_the_draft() {
    let mut input = Input::default();

    send(&mut input, "sent");
    type_text(&mut input, "half typed");

    input.handle_key(press(KeyCode::Up));
    assert_eq!(input.text(), "sent");

    input.handle_key(press(KeyCode::Down));
    assert_eq!(
        input.text(),
        "half typed",
        "the draft was set aside, not thrown away"
    );
}

#[test]
fn down_on_a_draft_does_nothing() {
    let mut input = Input::default();

    send(&mut input, "sent");
    type_text(&mut input, "typing");
    input.handle_key(press(KeyCode::Down));

    assert_eq!(input.text(), "typing");
}

#[test]
fn an_arrow_inside_a_multiline_prompt_moves_the_cursor() {
    let mut input = Input::default();

    send(&mut input, "history entry");
    type_text(&mut input, "top");
    input.handle_key(press(KeyCode::Enter));
    type_text(&mut input, "bottom");

    // The cursor is on the last line, so Up belongs to the text.
    input.handle_key(press(KeyCode::Up));

    assert_eq!(input.text(), "top\nbottom", "the text is untouched");
    assert_eq!(input.area.cursor().0, 0, "the cursor moved instead");

    // Now at the top, Up reaches the history.
    input.handle_key(press(KeyCode::Up));
    assert_eq!(input.text(), "history entry");
}

#[test]
fn a_recalled_prompt_can_be_edited_and_sent_again() {
    let mut input = Input::default();

    send(&mut input, "cargo test");
    input.handle_key(press(KeyCode::Up));
    type_text(&mut input, " --release");

    assert_eq!(submit(&mut input), Some("cargo test --release".to_owned()));
    assert_eq!(input.history, ["cargo test", "cargo test --release"]);
}

#[test]
fn sending_leaves_the_history_at_its_newest_end() {
    let mut input = Input::default();

    send(&mut input, "one");
    input.handle_key(press(KeyCode::Up));
    type_text(&mut input, "!");
    submit(&mut input);

    assert_eq!(input.recalled, None, "sending leaves the history behind");
    input.handle_key(press(KeyCode::Up));
    assert_eq!(
        input.text(),
        "one!",
        "browsing starts from the newest again"
    );
}

#[test]
fn the_same_prompt_twice_is_stored_once() {
    let mut input = Input::default();

    send(&mut input, "again");
    send(&mut input, "again");

    assert_eq!(input.history, ["again"]);
}

#[test]
fn the_history_does_not_grow_without_bound() {
    let mut input = Input::default();

    for index in 0..HISTORY_LIMIT + 20 {
        send(&mut input, &format!("prompt {index}"));
    }

    assert_eq!(input.history.len(), HISTORY_LIMIT);
    assert_eq!(
        input.history.last().unwrap(),
        &format!("prompt {}", HISTORY_LIMIT + 19),
        "the newest survives; the oldest are dropped"
    );
}

#[test]
fn a_seeded_history_is_recalled_newest_first() {
    let mut input = Input::default();

    input.seed(["oldest".to_owned(), "newest".to_owned()]);

    input.handle_key(press(KeyCode::Up));
    assert_eq!(input.text(), "newest");

    input.handle_key(press(KeyCode::Up));
    assert_eq!(input.text(), "oldest");
}

#[test]
fn a_prompt_sent_after_seeding_lands_on_top() {
    let mut input = Input::default();

    input.seed(["from the archive".to_owned()]);
    send(&mut input, "asked just now");

    input.handle_key(press(KeyCode::Up));
    assert_eq!(input.text(), "asked just now");

    input.handle_key(press(KeyCode::Up));
    assert_eq!(input.text(), "from the archive");
}

#[test]
fn seeding_obeys_the_same_cap() {
    let mut input = Input::default();

    input.seed((0..HISTORY_LIMIT + 20).map(|index| format!("prompt {index}")));

    assert_eq!(input.history.len(), HISTORY_LIMIT);
}

#[test]
fn an_empty_history_ignores_the_arrows() {
    let mut input = Input::default();

    type_text(&mut input, "typing");
    input.handle_key(press(KeyCode::Up));

    assert_eq!(input.text(), "typing");
}

#[test]
fn a_release_event_is_ignored() {
    let mut input = Input::default();
    let mut release = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
    release.kind = KeyEventKind::Release;

    input.handle_key(release);
    input.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));

    assert_eq!(input.height(TEST_WIDTH), MIN_HEIGHT, "nothing was typed");
}

use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

use h_core::tool::{DiffLine, DiffLineKind, DisplayBlock, Presentation, ToolCallStatus};

use crate::text::wrap;

/// Diff row washes, dark enough that the default foreground stays legible on top
/// of them. A saturated fill reads as a block of colour rather than as code.
const REMOVED_WASH: Color = Color::Rgb(0x4a, 0x1e, 0x24);
const ADDED_WASH: Color = Color::Rgb(0x1c, 0x3d, 0x28);

const MUTED: Color = Color::DarkGray;
const REMOVED_FG: Color = Color::Red;
const ADDED_FG: Color = Color::Green;

/// Where a wrapped title's later rows begin.
const TITLE_INDENT: &str = "  ";

/// The indent under a tool's title, matching the glyphs the blocks use.
const BLOCK_INDENT: &str = "   ";
const NESTED_INDENT: &str = "     ";

/// Where an inline image should be painted relative to a tool's rendered lines
/// (or relative to the full transcript after offset adjustment).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImagePlacement {
    pub path: String,
    pub row_offset: usize,
    pub col_offset: u16,
    pub cols: u16,
    pub rows: u16,
}

/// Output of rendering a single tool presentation, including any inline image
/// reservations.
pub struct RenderedTool {
    pub lines: Vec<Line<'static>>,
    pub images: Vec<ImagePlacement>,
}

/// Lays out one tool call: a title, its compact blocks, and — when `verbose`
/// is enabled — its detailed blocks.
pub fn render(presentation: &Presentation, width: usize, verbose: bool) -> Vec<Line<'static>> {
    render_with_images(presentation, width, verbose, (8, 16)).lines
}

/// Lays out one tool call and returns both its text rows and any inline image
/// regions positioned using the terminal cell pixel size `font_size`.
pub fn render_with_images(
    presentation: &Presentation,
    width: usize,
    verbose: bool,
    font_size: (u16, u16),
) -> RenderedTool {
    let mut lines = title(presentation, width);
    let mut images = Vec::new();

    for block in &presentation.blocks {
        render_block_into(block, width, font_size, &mut lines, &mut images);
    }

    if verbose {
        for block in &presentation.detail_blocks {
            render_block_into(block, width, font_size, &mut lines, &mut images);
        }
    }

    RenderedTool { lines, images }
}

/// The title, wrapped rather than left to run off the edge — a long command or
/// search pattern easily outruns a terminal.
fn title(presentation: &Presentation, width: usize) -> Vec<Line<'static>> {
    let indicator = match &presentation.status {
        ToolCallStatus::Running => "⟳ ",
        ToolCallStatus::Succeeded => "● ",
        ToolCallStatus::Failed { .. } => "✗ ",
    };

    let target = presentation.target.as_deref().unwrap_or("unknown");
    let text = format!(
        "{} {}({}) <- ({})",
        indicator, presentation.name, target, presentation.label
    );

    let inner = width.saturating_sub(TITLE_INDENT.len()).max(1);

    wrap(&crate::rainbow_spans(&text, Style::default()), inner)
        .into_iter()
        .enumerate()
        .map(|(offset, line)| {
            // A continuation is indented so it cannot be read as another entry
            // starting at the margin.
            if offset == 0 {
                return line;
            }

            let mut spans = vec![Span::raw(TITLE_INDENT)];
            spans.extend(line.spans);

            Line::from(spans)
        })
        .collect()
}

fn render_block_into(
    block: &DisplayBlock,
    width: usize,
    font_size: (u16, u16),
    lines: &mut Vec<Line<'static>>,
    images: &mut Vec<ImagePlacement>,
) {
    match block {
        DisplayBlock::Image {
            path,
            caption,
            width: img_width,
            height: img_height,
            max_rows,
        } => {
            let (cols, rows) = fit_image_cells(*img_width, *img_height, width, *max_rows, font_size);
            let row_offset = lines.len();
            images.push(ImagePlacement {
                path: path.clone(),
                row_offset,
                col_offset: BLOCK_INDENT.len() as u16,
                cols,
                rows,
            });
            for _ in 0..rows {
                lines.push(Line::default());
            }
            if let Some(caption) = caption.as_deref().filter(|text| !text.is_empty()) {
                lines.extend(indented(
                    BLOCK_INDENT,
                    "└ ",
                    caption,
                    width,
                    Style::default().fg(MUTED),
                ));
            }
        }
        other => lines.extend(render_block(other, width)),
    }
}

/// Computes the `(cols, rows)` cell box that preserves the image's aspect ratio
/// within the available transcript width and `max_rows`.
fn fit_image_cells(
    img_width: u32,
    img_height: u32,
    transcript_width: usize,
    max_rows: u16,
    font_size: (u16, u16),
) -> (u16, u16) {
    let avail_cols = transcript_width
        .saturating_sub(BLOCK_INDENT.len())
        .clamp(4, u16::MAX as usize) as u16;
    let max_rows = max_rows.clamp(1, 60);
    let (fw, fh) = (font_size.0.max(1) as f64, font_size.1.max(1) as f64);

    if img_width == 0 || img_height == 0 {
        return (avail_cols.min(40), max_rows);
    }

    let max_px_w = avail_cols as f64 * fw;
    let max_px_h = max_rows as f64 * fh;
    let scale = (max_px_w / img_width as f64).min(max_px_h / img_height as f64);
    let cols = ((img_width as f64 * scale) / fw)
        .ceil()
        .clamp(1.0, avail_cols as f64) as u16;
    let rows = ((img_height as f64 * scale) / fh)
        .ceil()
        .clamp(1.0, max_rows as f64) as u16;
    (cols, rows)
}

fn render_block(block: &DisplayBlock, width: usize) -> Vec<Line<'static>> {
    match block {
        DisplayBlock::Summary(summary) => {
            indented_spans(BLOCK_INDENT, "└ ", &summary_spans(summary), width)
        }
        DisplayBlock::TextOutput { content, .. } => {
            indented(BLOCK_INDENT, "└ ", content, width, Style::default())
        }
        DisplayBlock::KeyValue { entries } => entries
            .iter()
            .flat_map(|entry| {
                indented(
                    NESTED_INDENT,
                    "- ",
                    &format!("{}: {}", entry.key, entry.value),
                    width,
                    Style::default(),
                )
            })
            .collect(),
        DisplayBlock::CodeBlock {
            language,
            content,
            truncated_lines,
            show_line_numbers,
            start_line_number,
        } => {
            let style = if language.as_deref() == Some("console") {
                Style::default().fg(MUTED)
            } else {
                Style::default()
            };

            code_lines(
                content,
                *truncated_lines,
                *show_line_numbers,
                *start_line_number,
                style,
            )
        }
        DisplayBlock::Diff { lines } => diff_lines(lines, width),
        DisplayBlock::Table { headers, rows } => table_lines(headers, rows),
        DisplayBlock::Image { path, .. } => {
            indented(BLOCK_INDENT, "└ ", &format!("[Image: {path}]"), width, Style::default().fg(MUTED))
        }
    }
}

/// Colours edit diff summaries of the form `"-<removed> +<added> lines"` so
/// deletions read red and additions read green; other summaries stay plain.
fn summary_spans(summary: &str) -> Vec<Span<'static>> {
    if let Some((removed, added, suffix)) = parse_diff_summary(summary) {
        return vec![
            Span::styled(removed.to_owned(), Style::default().fg(REMOVED_FG)),
            Span::raw(" "),
            Span::styled(added.to_owned(), Style::default().fg(ADDED_FG)),
            Span::raw(suffix.to_owned()),
        ];
    }

    vec![Span::raw(summary.to_owned())]
}

fn parse_diff_summary(summary: &str) -> Option<(&str, &str, &str)> {
    let rest = summary.strip_prefix('-')?;
    let removed_digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if removed_digits == 0 {
        return None;
    }

    let (removed, after_removed) = summary.split_at(1 + removed_digits);
    let after_space = after_removed.strip_prefix(" +")?;
    let added_digits = after_space.bytes().take_while(u8::is_ascii_digit).count();
    if added_digits == 0 {
        return None;
    }

    let added = &after_removed[1..2 + added_digits];
    let suffix = &after_space[added_digits..];
    if suffix != " lines" {
        return None;
    }

    Some((removed, added, suffix))
}

/// Wraps `body` under a glyph, keeping continuation lines under the text.
fn indented(
    indent: &str,
    glyph: &str,
    body: &str,
    width: usize,
    style: Style,
) -> Vec<Line<'static>> {
    indented_spans(
        indent,
        glyph,
        &[Span::styled(body.to_owned(), style)],
        width,
    )
}

/// Wraps pre-styled `body` spans under a glyph, keeping continuation lines
/// aligned past the glyph.
fn indented_spans(
    indent: &str,
    glyph: &str,
    body: &[Span<'static>],
    width: usize,
) -> Vec<Line<'static>> {
    let lead = indent.len() + glyph.chars().count();
    let inner = width.saturating_sub(lead).max(1);

    wrap(body, inner)
        .into_iter()
        .enumerate()
        .map(|(offset, line)| {
            let prefix = if offset == 0 {
                format!("{indent}{glyph}")
            } else {
                " ".repeat(lead)
            };

            let mut spans = vec![Span::raw(prefix)];
            spans.extend(line.spans);

            Line::from(spans)
        })
        .collect()
}

fn code_lines(
    content: &str,
    truncated_lines: usize,
    show_line_numbers: bool,
    start_line_number: usize,
    style: Style,
) -> Vec<Line<'static>> {
    let lines = if content.is_empty() {
        vec![""]
    } else {
        content.lines().take(truncated_lines).collect::<Vec<_>>()
    };
    let last = start_line_number.saturating_add(lines.len().saturating_sub(1));
    let number_width = last.to_string().len();

    lines
        .into_iter()
        .enumerate()
        .map(|(offset, line)| {
            let content = if show_line_numbers {
                let number = start_line_number.saturating_add(offset);

                format!("{NESTED_INDENT}{number:>number_width$} {line}")
            } else {
                format!("{NESTED_INDENT}{line}")
            };

            Line::from(content).style(style)
        })
        .collect()
}

/// Lays out a diff line as `<number> <sign><text>`, washing changed rows the way
/// command-line tools colour them: removals red, additions green.
///
/// The colour is a background rather than a foreground because the row is filled
/// edge to edge; tinting the glyphs the same hue would leave them unreadable
/// against it.
fn diff_lines(lines: &[DiffLine], width: usize) -> Vec<Line<'static>> {
    let number_width = lines
        .iter()
        .map(|line| line.number)
        .max()
        .unwrap_or(0)
        .to_string()
        .len();

    lines
        .iter()
        .map(|line| {
            let (sign, wash) = match line.kind {
                DiffLineKind::Removed => ('-', Some(REMOVED_WASH)),
                DiffLineKind::Added => ('+', Some(ADDED_WASH)),
                DiffLineKind::Context => (' ', None),
            };

            let style = wash.map_or_else(Style::default, |wash| Style::default().bg(wash));
            let mut content = format!(
                "{NESTED_INDENT}{:>number_width$} {sign}{}",
                line.number, line.text
            );

            if wash.is_some() {
                let padding = width.saturating_sub(content.width());
                content.push_str(&" ".repeat(padding));
            }

            Line::from(Span::styled(content, style))
                // Filling the row to the edge is what makes the wash read as a band
                // rather than as highlighted text.
                .style(style)
        })
        .collect()
}

fn table_lines(headers: &[String], rows: &[Vec<String>]) -> Vec<Line<'static>> {
    let columns = headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));

    let widths = (0..columns)
        .map(|index| {
            let header = headers.get(index).map_or(0, String::len);

            rows.iter()
                .filter_map(|row| row.get(index))
                .map(String::len)
                .chain([header])
                .max()
                .unwrap_or(0)
        })
        .collect::<Vec<_>>();

    let row_line = |cells: &[String], style: Style| {
        let rendered = (0..columns)
            .map(|index| {
                let cell = cells.get(index).map(String::as_str).unwrap_or_default();

                format!("{cell:<width$}", width = widths[index])
            })
            .collect::<Vec<_>>()
            .join("  ");

        Line::from(Span::styled(format!("{NESTED_INDENT}{rendered}"), style))
    };

    let mut lines = Vec::new();

    if !headers.is_empty() {
        lines.push(row_line(headers, Style::default().fg(MUTED)));
    }

    lines.extend(rows.iter().map(|row| row_line(row, Style::default())));
    lines
}

#[cfg(test)]
mod tests {
    use h_core::tool::{KeyValueEntry, ToolCallId};
    use unicode_width::UnicodeWidthStr;

    use super::*;

    fn presentation(blocks: Vec<DisplayBlock>) -> Presentation {
        Presentation {
            call_id: ToolCallId("call-1".to_owned()),
            name: "Edit".to_owned(),
            label: "built-in".to_owned(),
            target: Some("src/main.rs".to_owned()),
            status: ToolCallStatus::Succeeded,
            blocks,
            detail_blocks: Vec::new(),
        }
    }

    fn texts(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    /// The lines a presentation's blocks draw, skipping however many the title
    /// took. Slicing a fixed offset would break the moment a title wraps.
    fn block_lines(presentation: &Presentation, width: usize) -> Vec<Line<'static>> {
        let mut bare = presentation.clone();
        bare.blocks = Vec::new();
        bare.detail_blocks = Vec::new();

        let title_rows = render(&bare, width, false).len();
        let mut lines = render(presentation, width, false);

        lines.split_off(title_rows)
    }

    fn block_rows(presentation: &Presentation, width: usize) -> Vec<String> {
        texts(&block_lines(presentation, width))
    }

    fn diff_line(number: usize, kind: DiffLineKind, text: &str) -> DiffLine {
        DiffLine {
            number,
            kind,
            text: text.to_owned(),
        }
    }

    #[test]
    fn the_title_reports_the_tool_and_its_status() {
        let lines = render(&presentation(Vec::new()), 60, false);

        assert_eq!(texts(&lines), ["●  Edit(src/main.rs) <- (built-in)"]);
    }

    #[test]
    fn compact_hides_detail_blocks_and_verbose_reveals_them() {
        let mut shown = presentation(vec![DisplayBlock::Summary("-1 +1 lines".to_owned())]);
        shown.detail_blocks = vec![DisplayBlock::Diff {
            lines: vec![
                diff_line(10, DiffLineKind::Removed, "old"),
                diff_line(10, DiffLineKind::Added, "new"),
            ],
        }];

        let compact = texts(&render(&shown, 60, false));
        assert_eq!(
            compact,
            [
                "●  Edit(src/main.rs) <- (built-in)",
                "   └ -1 +1 lines",
            ]
        );

        let verbose = texts(&render(&shown, 60, true))
            .into_iter()
            .map(|row| row.trim_end().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            verbose,
            [
                "●  Edit(src/main.rs) <- (built-in)",
                "   └ -1 +1 lines",
                "     10 -old",
                "     10 +new",
            ]
        );
    }

    #[test]
    fn a_long_title_wraps_instead_of_running_off_the_edge() {
        let mut shown = presentation(Vec::new());
        shown.name = "Bash".to_owned();
        shown.target = Some("cargo test --workspace --all-features -- --nocapture".to_owned());

        let rows = texts(&render(&shown, 30, false));

        assert!(rows.len() > 1, "it should have wrapped: {rows:?}");
        assert!(
            rows.iter().all(|row| row.chars().count() <= 30),
            "no row may outrun the terminal: {rows:?}"
        );
        assert!(
            rows[1].starts_with("  "),
            "a continuation is indented so it is not read as a new entry: {rows:?}"
        );
    }

    #[test]
    fn a_title_that_fits_stays_on_one_row() {
        assert_eq!(render(&presentation(Vec::new()), 60, false).len(), 1);
    }

    #[test]
    fn a_wrapped_title_still_carries_its_blocks() {
        let mut shown = presentation(vec![DisplayBlock::Summary("done".to_owned())]);
        shown.target = Some("a target long enough to force the title onto two rows".to_owned());

        assert_eq!(block_rows(&shown, 30), ["   └ done"]);
    }

    #[test]
    fn each_status_has_its_own_indicator() {
        let indicator = |status| {
            let mut shown = presentation(Vec::new());
            shown.status = status;

            texts(&render(&shown, 60, false))[0].chars().next().unwrap()
        };

        assert_eq!(indicator(ToolCallStatus::Running), '⟳');
        assert_eq!(indicator(ToolCallStatus::Succeeded), '●');
        assert_eq!(
            indicator(ToolCallStatus::Failed {
                message: "no".to_owned()
            }),
            '✗'
        );
    }

    #[test]
    fn edit_diff_summary_colours_deletions_red_and_additions_green() {
        let lines = block_lines(
            &presentation(vec![DisplayBlock::Summary("-12 +34 lines".to_owned())]),
            40,
        );
        assert_eq!(lines.len(), 1);

        let styled: Vec<(&str, Option<Color>)> = lines[0]
            .spans
            .iter()
            .map(|span| (span.content.as_ref(), span.style.fg))
            .collect();
        assert_eq!(
            styled,
            [
                ("   └ ", None),
                ("-12", Some(REMOVED_FG)),
                (" ", None),
                ("+34", Some(ADDED_FG)),
                (" ", None),
                ("lines", None),
            ]
        );
    }

    #[test]
    fn ordinary_summaries_are_not_recoloured() {
        let lines = block_lines(
            &presentation(vec![DisplayBlock::Summary(
                "Command exited with code 1".to_owned(),
            )]),
            40,
        );
        assert!(lines[0].spans.iter().all(|span| span.style.fg.is_none()));
    }

    #[test]
    fn a_summary_hangs_under_the_glyph() {
        let rows = block_rows(
            &presentation(vec![DisplayBlock::Summary(
                "alpha beta gamma delta".to_owned(),
            )]),
            20,
        );

        assert_eq!(
            rows,
            ["   └ alpha beta", "     gamma delta"],
            "the wrapped remainder lines up past the glyph"
        );
    }

    #[test]
    fn key_values_are_listed_one_per_row() {
        let rows = block_rows(
            &presentation(vec![DisplayBlock::KeyValue {
                entries: vec![KeyValueEntry {
                    key: "exit_code".to_owned(),
                    value: "0".to_owned(),
                }],
            }]),
            40,
        );

        assert_eq!(rows, ["     - exit_code: 0"]);
    }

    #[test]
    fn a_diff_puts_the_number_before_the_sign() {
        let rows = block_rows(
            &presentation(vec![DisplayBlock::Diff {
                lines: vec![
                    diff_line(9, DiffLineKind::Context, "kept"),
                    diff_line(10, DiffLineKind::Removed, "old"),
                    diff_line(10, DiffLineKind::Added, "new"),
                ],
            }]),
            40,
        );
        let content = rows.iter().map(|row| row.trim_end()).collect::<Vec<_>>();

        assert_eq!(content, ["      9  kept", "     10 -old", "     10 +new"]);
    }

    #[test]
    fn only_changed_diff_rows_are_washed() {
        let lines = block_lines(
            &presentation(vec![DisplayBlock::Diff {
                lines: vec![
                    diff_line(1, DiffLineKind::Context, "kept"),
                    diff_line(2, DiffLineKind::Removed, "old"),
                    diff_line(2, DiffLineKind::Added, "new"),
                ],
            }]),
            40,
        );

        let backgrounds = lines.iter().map(|line| line.style.bg).collect::<Vec<_>>();

        assert_eq!(
            backgrounds,
            [None, Some(REMOVED_WASH), Some(ADDED_WASH)],
            "the wash belongs to the whole row, not to its glyphs"
        );
    }

    #[test]
    fn changed_diff_rows_fill_the_available_width() {
        let width = 40;
        let rows = block_rows(
            &presentation(vec![DisplayBlock::Diff {
                lines: vec![
                    diff_line(1, DiffLineKind::Context, "kept"),
                    diff_line(2, DiffLineKind::Removed, "旧值"),
                    diff_line(2, DiffLineKind::Added, "新值"),
                ],
            }]),
            width,
        );

        assert!(UnicodeWidthStr::width(rows[0].as_str()) < width);
        assert_eq!(UnicodeWidthStr::width(rows[1].as_str()), width);
        assert_eq!(UnicodeWidthStr::width(rows[2].as_str()), width);
    }

    #[test]
    fn code_blocks_number_their_lines_when_asked() {
        let rows = block_rows(
            &presentation(vec![DisplayBlock::CodeBlock {
                language: None,
                content: "one\ntwo".to_owned(),
                truncated_lines: 10,
                show_line_numbers: true,
                start_line_number: 9,
            }]),
            40,
        );

        assert_eq!(rows, ["      9 one", "     10 two"]);
    }

    #[test]
    fn an_empty_code_block_still_gets_a_numbered_row() {
        let rows = block_rows(
            &presentation(vec![DisplayBlock::CodeBlock {
                language: None,
                content: String::new(),
                truncated_lines: 10,
                show_line_numbers: true,
                start_line_number: 42,
            }]),
            40,
        );

        assert_eq!(rows, ["     42 "]);
    }

    #[test]
    fn a_code_block_stops_at_its_truncation_limit() {
        let rows = block_rows(
            &presentation(vec![DisplayBlock::CodeBlock {
                language: None,
                content: "a\nb\nc\nd".to_owned(),
                truncated_lines: 2,
                show_line_numbers: false,
                start_line_number: 1,
            }]),
            40,
        );

        assert_eq!(rows, ["     a", "     b"]);
    }

    #[test]
    fn console_code_blocks_are_muted_without_affecting_other_languages() {
        let block = |language: &str| {
            block_lines(
                &presentation(vec![DisplayBlock::CodeBlock {
                    language: Some(language.to_owned()),
                    content: "output".to_owned(),
                    truncated_lines: 1,
                    show_line_numbers: false,
                    start_line_number: 1,
                }]),
                40,
            )
        };
        let (console, raw) = (block("console"), block("raw"));

        assert_eq!(console[0].style.fg, Some(MUTED));
        assert_eq!(raw[0].style.fg, None);
    }

    #[test]
    fn a_table_pads_its_columns_to_the_widest_cell() {
        let rows = block_rows(
            &presentation(vec![DisplayBlock::Table {
                headers: vec!["name".to_owned(), "n".to_owned()],
                rows: vec![vec!["a-long-name".to_owned(), "1".to_owned()]],
            }]),
            60,
        );

        assert_eq!(rows, ["     name         n", "     a-long-name  1"]);
    }
}

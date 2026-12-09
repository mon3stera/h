use std::collections::HashMap;

use image::DynamicImage;
use ratatui::{
    Frame,
    layout::{Rect, Size},
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use ratatui_image::{Image as ImageWidget, Resize, picker::Picker, protocol::Protocol};

use h_core::context::{SearchAction, SearchStatus, SearchView};

use crate::{
    banner, format_tokens, markdown, text,
    tool::{self, ImagePlacement},
    ui::markdown::parse_markdown,
    ui::{
        RenderGroup, RenderUnit, ToolGroupKind, ViewState, group_presentation,
        group_units_for_mode,
    },
};

const MAX_CACHED_IMAGES: usize = 24;
const MAX_CACHED_PROTOCOLS: usize = 48;

/// Opens the model's own prose, so it is as easy to pick out as a prompt.
const RESPONSE_MARKER: &str = "❋ ";
/// What its later rows keep, so the whole answer reads as one block.
const RESPONSE_INDENT: &str = "  ";

const PROMPT_MARKER: &str = "❯ ";
const PROMPT_INDENT: &str = "  ";

/// Closes a finished turn.
const DONE_MARKER: &str = "❃ ";

/// The conversation as drawable lines, kept between frames.
///
/// Laying the transcript out is the expensive part of drawing, and almost every
/// frame changes nothing about it: a keystroke in the input box, a spinner tick,
/// a scroll. So the lines are built once per change and then only sliced.
///
/// Slicing is also what keeps a long session cheap. Only the rows inside the
/// viewport are handed to the terminal, so a thousand entries cost no more to
/// draw than a dozen.
#[derive(Hash, PartialEq, Eq, Clone)]
struct ProtocolCacheKey {
    path: String,
    cols: u16,
    total_rows: u16,
    clip_top: u16,
    clip_bottom: u16,
}

#[derive(Default)]
struct ImageCache {
    decoded: HashMap<String, Result<DynamicImage, String>>,
    protocols: HashMap<ProtocolCacheKey, Result<Protocol, String>>,
}

impl ImageCache {
    fn decoded(&mut self, path: &str) -> &Result<DynamicImage, String> {
        if !self.decoded.contains_key(path) {
            if self.decoded.len() >= MAX_CACHED_IMAGES {
                self.decoded.clear();
            }
            let loaded = image::open(path).map_err(|error| error.to_string());
            self.decoded.insert(path.to_owned(), loaded);
        }
        &self.decoded[path]
    }

    fn protocol(
        &mut self,
        picker: &Picker,
        key: ProtocolCacheKey,
        vis_rows: u16,
    ) -> &Result<Protocol, String> {
        if !self.protocols.contains_key(&key) {
            if self.protocols.len() >= MAX_CACHED_PROTOCOLS {
                self.protocols.clear();
            }
            let built = match self.decoded(&key.path) {
                Ok(img) => {
                    let target = if key.clip_top == 0 && key.clip_bottom == 0 {
                        img.clone()
                    } else {
                        crop_vertical_slice(img, key.total_rows, key.clip_top, key.clip_bottom)
                    };
                    let resize = if key.clip_top == 0 && key.clip_bottom == 0 {
                        Resize::Fit(None)
                    } else {
                        Resize::Scale(None)
                    };
                    picker
                        .new_protocol(target, Size::new(key.cols, vis_rows), resize)
                        .map_err(|error| error.to_string())
                }
                Err(error) => Err(error.clone()),
            };
            self.protocols.insert(key.clone(), built);
        }
        &self.protocols[&key]
    }
}

fn crop_vertical_slice(
    img: &DynamicImage,
    total_rows: u16,
    clip_top: u16,
    clip_bottom: u16,
) -> DynamicImage {
    let (w, h) = (img.width().max(1), img.height().max(1));
    let total = f64::from(total_rows.max(1));
    let y0 = ((f64::from(clip_top) / total) * f64::from(h))
        .floor()
        .clamp(0.0, f64::from(h.saturating_sub(1))) as u32;
    let visible_rows = total_rows.saturating_sub(clip_top).saturating_sub(clip_bottom);
    let y1 = ((f64::from(clip_top.saturating_add(visible_rows)) / total) * f64::from(h))
        .ceil()
        .clamp(f64::from(y0.saturating_add(1)), f64::from(h)) as u32;
    img.crop_imm(0, y0, w, y1.saturating_sub(y0).max(1))
}

pub struct Transcript {
    lines: Vec<Line<'static>>,
    images: Vec<ImagePlacement>,
    picker: Picker,
    image_cache: ImageCache,
    built_from: Option<Build>,
    /// The current streaming response inside `lines`, if there is one.
    tail: Option<Tail>,
    /// Sorted line offsets for each turn's final output (used for quick
    /// turn-boundary navigation).
    turn_anchors: Vec<usize>,
    /// First visible row. `None` follows the newest output.
    top: Option<usize>,
    #[cfg(test)]
    full_builds: usize,
    #[cfg(test)]
    tail_builds: usize,
}

impl Default for Transcript {
    fn default() -> Self {
        Self::new(Picker::halfblocks())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Build {
    revision: u64,
    tail_revision: u64,
    units: usize,
    width: usize,
    verbose: bool,
}

impl Build {
    fn new(state: &ViewState, width: usize) -> Self {
        Self {
            revision: state.revision,
            tail_revision: state.tail_revision,
            units: state.units.len(),
            width,
            verbose: state.verbose,
        }
    }

    fn only_tail_changed_since(self, previous: Self) -> bool {
        let (Some(changes), Some(tail_changes)) = (
            self.revision.checked_sub(previous.revision),
            self.tail_revision.checked_sub(previous.tail_revision),
        ) else {
            return false;
        };

        changes > 0 && changes == tail_changes
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Tail {
    unit: usize,
    line: usize,
}

impl Transcript {
    pub fn new(picker: Picker) -> Self {
        Self {
            lines: Vec::new(),
            images: Vec::new(),
            picker,
            image_cache: ImageCache::default(),
            built_from: None,
            tail: None,
            turn_anchors: Vec::new(),
            top: None,
            #[cfg(test)]
            full_builds: 0,
            #[cfg(test)]
            tail_builds: 0,
        }
    }

    pub(crate) fn empty_sibling(&self) -> Self {
        Self::new(self.picker.clone())
    }

    /// Rebuilds the lines if the conversation or the width has changed.
    pub fn sync(&mut self, state: &ViewState, width: usize) {
        let current = Build::new(state, width);

        if let Some(previous) = self.built_from {
            if previous.revision == current.revision
                && previous.width == current.width
                && previous.verbose == current.verbose
            {
                return;
            }

            if previous.width == current.width
                && previous.verbose == current.verbose
                && current.only_tail_changed_since(previous)
                && self.rebuild_tail(state, previous.units, width)
            {
                self.built_from = Some(current);

                #[cfg(test)]
                {
                    self.tail_builds += 1;
                }

                return;
            }
        }

        let font_size = self.picker.font_size();
        (self.lines, self.images, self.tail, self.turn_anchors) =
            build(state, width, (font_size.width, font_size.height));
        self.built_from = Some(current);

        #[cfg(test)]
        {
            self.full_builds += 1;
        }
    }

    /// Paints any inline images intersecting the current transcript viewport.
    pub fn render_images(&mut self, frame: &mut Frame, area: Rect) {
        if self.images.is_empty() || area.width == 0 || area.height == 0 {
            return;
        }

        let top = self.top(area.height as usize);
        let bottom = (top + area.height as usize).min(self.lines.len());

        for placement in &self.images {
            let img_start = placement.row_offset;
            let img_end = img_start.saturating_add(placement.rows as usize);
            let vis_start = img_start.max(top);
            let vis_end = img_end.min(bottom);
            if vis_start >= vis_end {
                continue;
            }

            let vis_rows = (vis_end - vis_start) as u16;
            let draw_cols = placement
                .cols
                .min(area.width.saturating_sub(placement.col_offset));
            if draw_cols == 0 || vis_rows == 0 {
                continue;
            }

            let rect = Rect::new(
                area.x.saturating_add(placement.col_offset),
                area.y.saturating_add((vis_start - top) as u16),
                draw_cols,
                vis_rows,
            );
            let key = ProtocolCacheKey {
                path: placement.path.clone(),
                cols: draw_cols,
                total_rows: placement.rows,
                clip_top: (vis_start - img_start) as u16,
                clip_bottom: (img_end - vis_end) as u16,
            };

            match self.image_cache.protocol(&self.picker, key, vis_rows) {
                Ok(protocol) => {
                    if protocol.needs_placeholder(rect).is_some() {
                        frame.render_widget(
                            Paragraph::new(format!("[Image: {}]", placement.path))
                                .style(Style::default().fg(Color::DarkGray)),
                            rect,
                        );
                    } else {
                        frame.render_widget(ImageWidget::new(protocol), rect);
                    }
                }
                Err(error) => {
                    frame.render_widget(
                        Paragraph::new(format!("[Image error: {error}]"))
                            .style(Style::default().fg(Color::Red)),
                        rect,
                    );
                }
            }
        }
    }

    fn rebuild_tail(&mut self, state: &ViewState, previous_units: usize, width: usize) -> bool {
        let Some((unit, RenderUnit::Text(text))) = state
            .units
            .len()
            .checked_sub(1)
            .and_then(|unit| state.units.get(unit).map(|entry| (unit, entry)))
        else {
            return false;
        };
        let line = if state.units.len() == previous_units {
            let Some(tail) = self.tail.filter(|tail| tail.unit == unit) else {
                return false;
            };

            self.lines.truncate(tail.line);
            tail.line
        } else if previous_units.checked_add(1) == Some(state.units.len()) && self.tail.is_none() {
            self.lines.len()
        } else {
            return false;
        };

        let is_new_tail = self.tail.is_none();
        let rendered = response(&parse_markdown(text), width);
        let content_line = if line > 0 && !rendered.is_empty() {
            line + 1
        } else {
            line
        };
        append(&mut self.lines, rendered);
        self.tail = Some(Tail { unit, line });
        if is_new_tail {
            push_anchor(&mut self.turn_anchors, content_line);
        }
        true
    }

    /// Observation points for tests; drawing goes through [`Self::visible`].
    #[cfg(test)]
    pub fn height(&self) -> usize {
        self.lines.len()
    }

    /// The rows to draw for a viewport of `height` rows.
    pub fn visible(&self, height: usize) -> &[Line<'static>] {
        let top = self.top(height);
        let bottom = (top + height).min(self.lines.len());

        &self.lines[top..bottom]
    }

    /// Whether the view is following the newest output.
    #[cfg(test)]
    pub fn is_pinned(&self) -> bool {
        self.top.is_none()
    }

    pub fn pin(&mut self) {
        self.top = None;
    }

    /// Scrolls by whole rows, pinning again on reaching the bottom so new output
    /// keeps arriving into view.
    pub fn scroll(&mut self, delta: isize, height: usize) {
        let last_top = self.last_top(height);
        let top = self.top(height).saturating_add_signed(delta).min(last_top);

        self.top = (top < last_top).then_some(top);
    }

    /// Jumps to the previous turn's final output (strictly above the current
    /// viewport top). Stays put when no earlier turn anchor exists.
    pub fn jump_prev_turn(&mut self, height: usize) {
        let current = self.top(height);
        if let Some(&target) = self.turn_anchors.iter().rev().find(|&&row| row < current) {
            let last_top = self.last_top(height);
            let top = target.min(last_top);
            self.top = (top < last_top).then_some(top);
        }
    }

    /// Jumps to the next turn's final output (strictly below the current
    /// viewport top), re-pinning to the newest output once past the last turn.
    pub fn jump_next_turn(&mut self, height: usize) {
        let current = self.top(height);
        let last_top = self.last_top(height);
        match self.turn_anchors.iter().find(|&&row| row > current) {
            Some(&target) if target < last_top => self.top = Some(target),
            _ => self.top = None,
        }
    }

    fn top(&self, height: usize) -> usize {
        let last_top = self.last_top(height);
        self.top.map_or(last_top, |top| top.min(last_top))
    }

    /// The topmost row that still fills the viewport.
    fn last_top(&self, height: usize) -> usize {
        self.lines.len().saturating_sub(height)
    }
}

fn build(
    state: &ViewState,
    width: usize,
    font_size: (u16, u16),
) -> (
    Vec<Line<'static>>,
    Vec<ImagePlacement>,
    Option<Tail>,
    Vec<usize>,
) {
    let mut lines = Vec::new();
    let mut images = Vec::new();
    let mut tail = None;
    let mut turn_anchors = Vec::new();
    // Tracks the latest assistant output line within the current turn so that
    // when the turn closes (`Done`), we anchor at its final response.
    let mut current_turn_output: Option<usize> = None;

    if let Some(startup) = &state.startup {
        lines.extend(banner::render(
            &startup.model,
            startup.thinking_effort.as_deref(),
            width,
        ));
        lines.push(Line::default());
    }

    for group in group_units_for_mode(&state.units, state.verbose) {
        let streamed = matches!(
            &group,
            RenderGroup::Unit(unit)
                if matches!(unit, RenderUnit::Text(_))
                    && state.units.last().is_some_and(|last| std::ptr::eq(*unit, last))
        );
        let is_prompt = matches!(&group, RenderGroup::Unit(RenderUnit::Prompt(_)));
        let is_response = matches!(
            &group,
            RenderGroup::Unit(RenderUnit::Text(_) | RenderUnit::ParsedMarkdown(_))
        );
        let is_done = matches!(&group, RenderGroup::Unit(RenderUnit::Done(..)));

        let (rendered, mut group_images) = match group {
            RenderGroup::Tool(presentation) => {
                let out = tool::render_with_images(presentation, width, state.verbose, font_size);
                (out.lines, out.images)
            }
            RenderGroup::Explore(run) => (
                tool::render(
                    &group_presentation(ToolGroupKind::Explore, &run),
                    width,
                    state.verbose,
                ),
                Vec::new(),
            ),
            RenderGroup::Edit(run) => (
                tool::render(
                    &group_presentation(ToolGroupKind::Edit, &run),
                    width,
                    state.verbose,
                ),
                Vec::new(),
            ),
            RenderGroup::Bash(run) => (
                tool::render(
                    &group_presentation(ToolGroupKind::Bash, &run),
                    width,
                    state.verbose,
                ),
                Vec::new(),
            ),
            RenderGroup::Unit(unit) => match unit {
                RenderUnit::Text(text) => (response(&parse_markdown(text), width), Vec::new()),
                RenderUnit::ParsedMarkdown(blocks) => (response(blocks, width), Vec::new()),
                RenderUnit::Prompt(text) => (prompt(text, width), Vec::new()),
                RenderUnit::Search(search) => (render_search(search, width), Vec::new()),
                RenderUnit::Done(elapsed, tokens) => {
                    let tokens = tokens
                        .map(|tokens| format!(" ↓ {}", format_tokens(tokens)))
                        .unwrap_or_default();

                    (
                        vec![Line::from(Span::styled(
                            format!("{DONE_MARKER}Done for {}s{tokens}", elapsed.as_secs()),
                            Style::default().fg(Color::DarkGray),
                        ))],
                        Vec::new(),
                    )
                }
                RenderUnit::Err(error) => (
                    vec![Line::from(ratatui::text::Span::styled(
                        format!("✖ {error}"),
                        ratatui::style::Style::default().fg(ratatui::style::Color::Red),
                    ))],
                    Vec::new(),
                ),
                RenderUnit::Notice(message) => (
                    text::wrap(
                        &[Span::styled(format!("! {message}"), Style::default().fg(Color::Yellow))],
                        width,
                    ),
                    Vec::new(),
                ),
                // Still marks where a response begins, but draws as nothing.
                RenderUnit::Separator => continue,
                RenderUnit::Tool(presentation) => {
                    let out =
                        tool::render_with_images(presentation, width, state.verbose, font_size);
                    (out.lines, out.images)
                }
            },
        };
        let line = lines.len();
        let content_line = if !lines.is_empty() && !rendered.is_empty() {
            line + 1
        } else {
            line
        };

        for placement in &mut group_images {
            placement.row_offset = placement.row_offset.saturating_add(content_line);
        }
        images.extend(group_images);
        append(&mut lines, rendered);

        if is_prompt {
            if let Some(pending) = current_turn_output.take() {
                push_anchor(&mut turn_anchors, pending);
            }
        } else if is_response {
            current_turn_output = Some(content_line);
        } else if is_done {
            let anchor = current_turn_output.take().unwrap_or(content_line);
            push_anchor(&mut turn_anchors, anchor);
        }

        if streamed {
            tail = Some(Tail {
                unit: state.units.len() - 1,
                line,
            });
        }
    }

    // If the latest turn is still in progress (no `Done` yet), still include
    // its latest output so navigating up from a long tail lands on its start.
    if let Some(pending) = current_turn_output {
        push_anchor(&mut turn_anchors, pending);
    }

    (lines, images, tail, turn_anchors)
}

fn push_anchor(anchors: &mut Vec<usize>, row: usize) {
    if anchors.last().copied() != Some(row) {
        anchors.push(row);
    }
}

fn append(lines: &mut Vec<Line<'static>>, rendered: Vec<Line<'static>>) {
    if rendered.is_empty() {
        return;
    }

    // One blank row between entries, as the old row gap gave them.
    if !lines.is_empty() {
        lines.push(Line::default());
    }

    lines.extend(rendered);
}

const SEARCH_SOURCE_LIMIT: usize = 5;

fn render_search(search: &SearchView, width: usize) -> Vec<Line<'static>> {
    let (indicator, indicator_style) = match search.status() {
        SearchStatus::Running => ("⟳ ", Style::default().fg(Color::Yellow)),
        SearchStatus::Succeeded => ("● ", Style::default().fg(Color::Cyan)),
        SearchStatus::Failed => ("✗ ", Style::default().fg(Color::Red)),
    };
    let (label, sources) = match search.action() {
        Some(SearchAction::Query { query, sources }) => (
            format!("Searched the web for {query:?}"),
            sources.as_slice(),
        ),
        Some(SearchAction::Open { url: Some(url) }) => (format!("Opened {url}"), &[][..]),
        Some(SearchAction::Open { url: None }) => ("Opened a web page".to_owned(), &[][..]),
        Some(SearchAction::Find { url, pattern }) => {
            (format!("Found {pattern:?} in {url}"), &[][..])
        }
        None => ("Searching the web".to_owned(), &[][..]),
    };
    let inner = width.saturating_sub(indicator.chars().count()).max(1);
    let mut lines = text::wrap(&crate::rainbow_spans(&label, Style::default()), inner)
        .into_iter()
        .enumerate()
        .map(|(offset, line)| {
            let lead = if offset == 0 {
                Span::styled(indicator, indicator_style)
            } else {
                Span::raw("  ")
            };
            let mut spans = vec![lead];
            spans.extend(line.spans);

            Line::from(spans)
        })
        .collect::<Vec<_>>();

    for source in sources.iter().take(SEARCH_SOURCE_LIMIT) {
        let label = source
            .title()
            .map(|title| format!("{title} — {}", source.url()))
            .unwrap_or_else(|| source.url().to_owned());
        let source_lines = text::wrap(
            &[Span::styled(label, Style::default().fg(Color::DarkGray))],
            width.saturating_sub(4).max(1),
        );

        lines.extend(source_lines.into_iter().enumerate().map(|(offset, line)| {
            let mut spans = vec![Span::raw(if offset == 0 { "  └ " } else { "    " })];
            spans.extend(line.spans);

            Line::from(spans)
        }));
    }

    if sources.len() > SEARCH_SOURCE_LIMIT {
        lines.push(Line::from(Span::styled(
            format!("    ... +{} sources", sources.len() - SEARCH_SOURCE_LIMIT),
            Style::default().fg(Color::DarkGray),
        )));
    }

    lines
}

/// Marks a prompt and wraps its continuation rows past the marker.
fn prompt(content: &str, width: usize) -> Vec<Line<'static>> {
    // Colour the original single-line representation first, then split it, so
    // wrapping does not change the established hue sequence.
    let mut marker = crate::rainbow(&format!("{PROMPT_MARKER}{content}")).spans;
    let mut colored = marker.split_off(PROMPT_MARKER.chars().count()).into_iter();
    let inner = width.saturating_sub(PROMPT_INDENT.len()).max(1);

    text::wrap(&[Span::raw(content.to_owned())], inner)
        .into_iter()
        .enumerate()
        .map(|(offset, line)| {
            if offset > 0 && line.spans.is_empty() {
                return line;
            }

            let content = line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>();
            let body = content.chars().map(|character| {
                colored
                    .by_ref()
                    .find(|span| span.content.starts_with(character))
                    .unwrap_or_else(|| Span::raw(character.to_string()))
            });

            let mut spans = if offset == 0 {
                marker.clone()
            } else {
                vec![Span::raw(PROMPT_INDENT)]
            };
            spans.extend(body);

            Line::from(spans)
        })
        .collect()
}

/// Marks and indents a response so it reads as one answer rather than as loose
/// paragraphs between the tool calls around it.
fn response(blocks: &[crate::ui::markdown::MarkdownBlock], width: usize) -> Vec<Line<'static>> {
    // The marker and indent are the same width, so the text is laid out once for
    // both and nothing overflows.
    let inner = width.saturating_sub(RESPONSE_INDENT.len()).max(1);

    markdown::render(blocks, inner)
        .into_iter()
        .enumerate()
        .map(|(offset, line)| {
            // A blank row between blocks stays blank; indenting it would leave
            // trailing spaces in anything copied off the screen.
            if offset > 0 && line.spans.is_empty() {
                return line;
            }

            let lead = if offset == 0 {
                Span::styled(RESPONSE_MARKER, Style::default().fg(Color::Cyan))
            } else {
                Span::raw(RESPONSE_INDENT)
            };

            let mut spans = vec![lead];
            spans.extend(line.spans);

            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{StartupInfo, reduce_view_event};
    use h_core::context::SearchSource;
    use h_core::event::AgentViewEvent;

    fn state(units: Vec<RenderUnit>) -> ViewState {
        ViewState {
            units,
            revision: 1,
            ..ViewState::default()
        }
    }

    fn prompts(count: usize) -> Vec<RenderUnit> {
        (0..count)
            .map(|index| RenderUnit::Prompt(format!("prompt {index}")))
            .collect()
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

    #[test]
    #[ignore = "timing probe, run explicitly"]
    fn probe_cost_by_entry_count() {
        use std::time::Instant;

        let prose = "Some explanatory prose about the change.\n\nWith a second paragraph and a `code` span.";

        for count in [50_usize, 200, 500, 1000] {
            let mut state = state(
                (0..count)
                    .map(|_| RenderUnit::ParsedMarkdown(parse_markdown(prose)))
                    .collect(),
            );
            let mut transcript = Transcript::default();

            let started = Instant::now();
            transcript.sync(&state, 100);
            let rebuild = started.elapsed();

            // Steady state: nothing changed, so a frame only slices.
            let started = Instant::now();
            for _ in 0..100 {
                transcript.sync(&state, 100);
                std::hint::black_box(transcript.visible(40));
            }
            let idle = started.elapsed() / 100;

            state.push_unit(RenderUnit::Prompt("next prompt".to_owned()));
            transcript.sync(&state, 100);

            // Streaming: only the unfinished response tail changes.
            let started = Instant::now();
            for _ in 0..20 {
                reduce_view_event(
                    &mut state,
                    AgentViewEvent::TextDelta("next chunk ".to_owned()),
                )
                .unwrap();
                transcript.sync(&state, 100);
                std::hint::black_box(transcript.visible(40));
            }
            let streaming = started.elapsed() / 20;

            // A non-tail change still takes the conservative full path.
            let started = Instant::now();
            for _ in 0..20 {
                state.revision += 1;
                transcript.sync(&state, 100);
                std::hint::black_box(transcript.visible(40));
            }
            let full = started.elapsed() / 20;

            println!(
                "PROBE n={count:<5} rebuild={rebuild:>10.2?}  idle={idle:>10.2?}  streaming={streaming:>10.2?}  full={full:>10.2?}"
            );
        }
    }

    #[test]
    fn entries_are_separated_by_a_blank_row() {
        let mut transcript = Transcript::default();
        transcript.sync(&state(prompts(2)), 40);

        assert_eq!(
            texts(transcript.visible(10)),
            ["❯ prompt 0", "", "❯ prompt 1"]
        );
    }

    #[test]
    fn search_results_show_the_query_and_a_bounded_source_preview() {
        let sources = (1..=7)
            .map(|index| SearchSource::new(format!("https://example.com/{index}"), None))
            .collect();
        let search = SearchView::new(
            "ws-1",
            SearchStatus::Succeeded,
            Some(SearchAction::Query {
                query: "Rust async runtimes".to_owned(),
                sources,
            }),
        );
        let mut transcript = Transcript::default();

        transcript.sync(&state(vec![RenderUnit::Search(search)]), 80);

        assert_eq!(
            texts(transcript.visible(20)),
            [
                "● Searched the web for \"Rust async runtimes\"",
                "  └ https://example.com/1",
                "  └ https://example.com/2",
                "  └ https://example.com/3",
                "  └ https://example.com/4",
                "  └ https://example.com/5",
                "    ... +2 sources",
            ]
        );

        let lines = transcript.visible(20);
        let label = &lines[0].spans[1..];
        assert!(label.iter().all(|span| span.style.fg.is_some()));
        assert_ne!(label[0].style.fg, label[label.len() - 1].style.fg);
        assert_eq!(lines[1].spans[1].style.fg, Some(Color::DarkGray));
    }

    #[test]
    fn a_response_is_marked_and_its_later_rows_indented() {
        let mut transcript = Transcript::default();
        transcript.sync(
            &state(vec![RenderUnit::Text("alpha beta gamma delta".to_owned())]),
            14,
        );

        assert_eq!(
            texts(transcript.visible(10)),
            ["❋ alpha beta", "  gamma delta"]
        );
    }

    #[test]
    fn a_marked_response_still_fits_the_width() {
        const WIDTH: usize = 12;

        let mut transcript = Transcript::default();
        transcript.sync(
            &state(vec![RenderUnit::Text("one two three four five".to_owned())]),
            WIDTH,
        );

        for row in texts(transcript.visible(20)) {
            assert!(
                row.chars().count() <= WIDTH,
                "the marker has to be paid for out of the width: {row:?}"
            );
        }
    }

    #[test]
    fn a_blank_row_between_blocks_stays_blank() {
        let mut transcript = Transcript::default();
        transcript.sync(
            &state(vec![RenderUnit::Text("first\n\nsecond".to_owned())]),
            40,
        );

        assert_eq!(
            texts(transcript.visible(10)),
            ["❋ first", "", "  second"],
            "indenting an empty row would leave trailing spaces behind"
        );
    }

    #[test]
    fn a_finished_turn_is_summarised_in_grey() {
        let mut transcript = Transcript::default();
        transcript.sync(
            &state(vec![RenderUnit::Done(
                std::time::Duration::from_secs(48),
                Some(5_500),
            )]),
            40,
        );

        let lines = transcript.visible(10);

        assert_eq!(texts(lines), ["❃ Done for 48s ↓ 5.5K"]);
        assert_eq!(
            lines[0].spans[0].style.fg,
            Some(Color::DarkGray),
            "it reports rather than announces"
        );
    }

    #[test]
    fn a_notice_is_yellow_and_starts_with_an_exclamation_mark() {
        let mut transcript = Transcript::default();
        transcript.sync(
            &state(vec![RenderUnit::Notice("context compacted".to_owned())]),
            40,
        );

        let lines = transcript.visible(10);

        assert_eq!(texts(lines), ["! context compacted"]);
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::Yellow));
    }

    #[test]
    fn a_summary_rounds_down_to_whole_seconds() {
        let mut transcript = Transcript::default();
        transcript.sync(
            &state(vec![RenderUnit::Done(
                std::time::Duration::from_millis(1_900),
                None,
            )]),
            40,
        );

        assert_eq!(texts(transcript.visible(10)), ["❃ Done for 1s"]);
    }

    #[test]
    fn a_prompt_is_not_given_the_response_marker() {
        let mut transcript = Transcript::default();
        transcript.sync(&state(prompts(1)), 40);

        assert_eq!(texts(transcript.visible(10)), ["❯ prompt 0"]);
    }

    #[test]
    fn a_prompt_wraps_past_its_marker() {
        let mut transcript = Transcript::default();
        transcript.sync(
            &state(vec![RenderUnit::Prompt(
                "alpha beta gamma delta".to_owned(),
            )]),
            14,
        );

        assert_eq!(
            texts(transcript.visible(10)),
            ["❯ alpha beta", "  gamma delta"]
        );
    }

    #[test]
    fn a_prompt_wraps_cjk_by_display_width() {
        let mut transcript = Transcript::default();
        transcript.sync(&state(vec![RenderUnit::Prompt("中文测试".to_owned())]), 6);

        assert_eq!(texts(transcript.visible(10)), ["❯ 中文", "  测试"]);
    }

    #[test]
    fn a_multiline_prompt_preserves_blank_rows() {
        let mut transcript = Transcript::default();
        transcript.sync(
            &state(vec![RenderUnit::Prompt("one\n\ntwo".to_owned())]),
            40,
        );

        assert_eq!(texts(transcript.visible(10)), ["❯ one", "", "  two"]);
    }

    #[test]
    fn a_separator_draws_nothing_and_adds_no_gap() {
        let mut transcript = Transcript::default();
        transcript.sync(
            &state(vec![
                RenderUnit::Prompt("one".to_owned()),
                RenderUnit::Separator,
                RenderUnit::Prompt("two".to_owned()),
            ]),
            40,
        );

        assert_eq!(texts(transcript.visible(10)), ["❯ one", "", "❯ two"]);
    }

    #[test]
    fn the_banner_leads_the_transcript() {
        let mut transcript = Transcript::default();
        let mut state = state(prompts(1));
        state.startup = Some(StartupInfo {
            model: "test-model".to_owned(),
            thinking_effort: Some("high".to_owned()),
        });

        transcript.sync(&state, 80);

        assert!(
            texts(transcript.visible(20))
                .iter()
                .any(|line| line.contains("test-model with high thinking effort"))
        );
    }

    #[test]
    fn lines_are_reused_until_the_conversation_changes() {
        let mut transcript = Transcript::default();
        let mut state = state(prompts(1));

        transcript.sync(&state, 40);
        let built = transcript.built_from;

        transcript.sync(&state, 40);
        assert_eq!(transcript.built_from, built, "no change, no rebuild");

        state.revision += 1;
        transcript.sync(&state, 40);
        assert_ne!(transcript.built_from, built, "a change rebuilds");
    }

    #[test]
    fn streaming_rebuilds_only_the_response_tail() {
        let mut transcript = Transcript::default();
        let mut state = state(vec![
            RenderUnit::ParsedMarkdown(parse_markdown("old response")),
            RenderUnit::Separator,
            RenderUnit::Prompt("next prompt".to_owned()),
        ]);

        transcript.sync(&state, 40);
        assert_eq!(transcript.full_builds, 1);

        reduce_view_event(
            &mut state,
            AgentViewEvent::TextDelta("streaming".to_owned()),
        )
        .unwrap();
        transcript.sync(&state, 40);

        reduce_view_event(
            &mut state,
            AgentViewEvent::TextDelta(" response".to_owned()),
        )
        .unwrap();
        transcript.sync(&state, 40);

        assert_eq!(transcript.full_builds, 1);
        assert_eq!(transcript.tail_builds, 2);
        assert_eq!(
            texts(transcript.visible(10)).last().unwrap(),
            "❋ streaming response"
        );

        reduce_view_event(&mut state, AgentViewEvent::Completed).unwrap();
        transcript.sync(&state, 40);

        assert_eq!(transcript.full_builds, 2, "completion freezes the response");
    }

    #[test]
    fn token_usage_reuses_the_cached_lines() {
        let mut transcript = Transcript::default();
        let mut state = state(prompts(1));

        transcript.sync(&state, 40);
        reduce_view_event(
            &mut state,
            AgentViewEvent::TokenUsage {
                context: Some(12_000),
                turn: Some(800),
            },
        )
        .unwrap();
        transcript.sync(&state, 40);

        assert_eq!(transcript.full_builds, 1);
        assert_eq!(transcript.tail_builds, 0);
    }

    #[test]
    fn collapsing_from_verbose_to_compact_clamps_an_unpinned_scroll_offset() {
        use h_core::tool::{DisplayBlock, Presentation, ToolCallId, ToolCallStatus};

        let mut transcript = Transcript::default();
        let mut state = state(vec![RenderUnit::Tool(Presentation {
            call_id: ToolCallId("call-1".to_owned()),
            name: "Bash".to_owned(),
            label: "built-in".to_owned(),
            target: Some("cargo test".to_owned()),
            status: ToolCallStatus::Succeeded,
            blocks: vec![DisplayBlock::Summary("Command completed".to_owned())],
            detail_blocks: vec![DisplayBlock::CodeBlock {
                language: Some("console".to_owned()),
                content: (1..=30)
                    .map(|index| format!("line {index}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                truncated_lines: 30,
                show_line_numbers: false,
                start_line_number: 1,
            }],
        })]);

        state.toggle_verbose();
        transcript.sync(&state, 40);
        transcript.scroll(-5, 10);
        assert!(!transcript.is_pinned());

        state.toggle_verbose();
        transcript.sync(&state, 40);

        let visible = texts(transcript.visible(10));
        assert!(
            visible.iter().any(|line| line.contains("Command completed")),
            "visible rows should remain non-empty after shrinking: {visible:?}"
        );
    }

    #[test]
    fn a_resize_rebuilds_the_lines() {
        let mut transcript = Transcript::default();
        let state = state(vec![RenderUnit::Text("alpha beta gamma".to_owned())]);

        transcript.sync(&state, 40);
        let wide = transcript.height();

        transcript.sync(&state, 8);

        assert!(transcript.height() > wide, "narrower wraps into more rows");
    }

    #[test]
    fn only_a_viewport_worth_of_rows_is_handed_over() {
        let mut transcript = Transcript::default();
        transcript.sync(&state(prompts(500)), 40);

        assert_eq!(
            transcript.visible(10).len(),
            10,
            "the other rows are never touched"
        );
    }

    #[test]
    fn the_newest_output_is_shown_by_default() {
        let mut transcript = Transcript::default();
        transcript.sync(&state(prompts(50)), 40);

        assert_eq!(texts(transcript.visible(3)).last().unwrap(), "❯ prompt 49");
    }

    #[test]
    fn scrolling_up_moves_away_from_the_bottom() {
        let mut transcript = Transcript::default();
        transcript.sync(&state(prompts(50)), 40);

        transcript.scroll(-4, 10);

        assert!(!transcript.is_pinned());
        assert_ne!(texts(transcript.visible(10)).last().unwrap(), "❯ prompt 49");
    }

    #[test]
    fn scrolling_back_to_the_bottom_starts_following_again() {
        let mut transcript = Transcript::default();
        transcript.sync(&state(prompts(50)), 40);

        transcript.scroll(-4, 10);
        transcript.scroll(4, 10);

        assert!(
            transcript.is_pinned(),
            "reaching the bottom should resume following new output"
        );
    }

    #[test]
    fn scrolling_stops_at_the_top() {
        let mut transcript = Transcript::default();
        transcript.sync(&state(prompts(50)), 40);

        transcript.scroll(-10_000, 10);

        assert_eq!(texts(transcript.visible(10))[0], "❯ prompt 0");
    }

    #[test]
    fn a_transcript_shorter_than_the_viewport_starts_at_its_first_row() {
        let mut transcript = Transcript::default();
        transcript.sync(&state(prompts(2)), 40);

        assert_eq!(texts(transcript.visible(50))[0], "❯ prompt 0");
    }

    #[test]
    fn turn_boundary_jumps_land_on_each_turns_final_output() {
        let mut transcript = Transcript::default();
        let long_body = (0..12)
            .map(|i| format!("detail line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let units = vec![
            RenderUnit::Prompt("first question".to_owned()),
            RenderUnit::ParsedMarkdown(parse_markdown("intermediate thought 1")),
            RenderUnit::ParsedMarkdown(parse_markdown(&format!("final answer 1\n{long_body}"))),
            RenderUnit::Done(std::time::Duration::from_secs(3), None),
            RenderUnit::Prompt("second question".to_owned()),
            RenderUnit::ParsedMarkdown(parse_markdown("intermediate thought 2")),
            RenderUnit::ParsedMarkdown(parse_markdown(&format!("final answer 2\n{long_body}"))),
            RenderUnit::Done(std::time::Duration::from_secs(4), None),
        ];

        transcript.sync(&state(units), 40);
        let viewport = 6;
        assert!(transcript.is_pinned());

        // First jump up from the bottom of a long turn 2 lands on turn 2's final answer.
        transcript.jump_prev_turn(viewport);
        assert!(!transcript.is_pinned());
        assert!(texts(transcript.visible(viewport))[0].starts_with("❋ final answer 2"));

        // Second jump up skips intermediate thought 1 and lands on turn 1's final answer.
        transcript.jump_prev_turn(viewport);
        assert!(texts(transcript.visible(viewport))[0].starts_with("❋ final answer 1"));

        // Jump forward moves back to turn 2's final answer, then re-pins to bottom.
        transcript.jump_next_turn(viewport);
        assert!(texts(transcript.visible(viewport))[0].starts_with("❋ final answer 2"));

        transcript.jump_next_turn(viewport);
        assert!(transcript.is_pinned());
    }
}

//! Independent transcripts alongside the main conversation.

use std::{future::poll_fn, task::Poll, time::Instant};

use h_core::event::AgentViewEvent;
use h_subagent::manager::SubagentTranscript;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Margin, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use tokio::sync::mpsc::{Receiver, UnboundedReceiver};
use unicode_width::UnicodeWidthStr;

use crate::{
    input::Input,
    transcript::Transcript,
    ui::{RenderUnit, ViewState, reduce_view_event},
};

use super::status::{thinking_label, turn_spinner};

const MAX_SIDE_TABS: usize = 8;

fn padded(area: Rect) -> Rect {
    // Leave the full width to the transcript on very narrow terminals.
    area.inner(Margin::new(if area.width >= 16 { 2 } else { 0 }, 0))
}

#[derive(Default)]
pub(super) struct Tabs {
    selected: usize, // 0 is the permanent Main tab
    side_tabs: Vec<SideTab>,
    hitboxes: Vec<(Rect, usize)>,
    next_btw: usize,
    next_poll: usize,
}

pub(super) struct SideTab {
    title: String,
    thinking_label: &'static str,
    updates: Option<TabUpdates>,
    pub(super) subagent: Option<SubagentComposer>,
    pub(super) state: ViewState,
    pub(super) transcript: Transcript,
    pub(super) viewport: u16,
    status: TabStatus,
}

pub(super) struct SubagentComposer {
    pub(super) id: String,
    pub(super) input: Input,
}

enum TabUpdates {
    Btw(Receiver<AgentViewEvent>),
    Subagent(UnboundedReceiver<AgentViewEvent>),
}

impl TabUpdates {
    fn poll_recv(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Option<AgentViewEvent>> {
        match self {
            Self::Btw(receiver) => receiver.poll_recv(cx),
            Self::Subagent(receiver) => receiver.poll_recv(cx),
        }
    }

    fn try_recv(&mut self) -> Result<AgentViewEvent, tokio::sync::mpsc::error::TryRecvError> {
        match self {
            Self::Btw(receiver) => receiver.try_recv(),
            Self::Subagent(receiver) => receiver.try_recv(),
        }
    }
}

#[derive(Clone, Copy)]
enum TabStatus {
    Waiting,
    Running(Instant),
    Done,
    Failed,
    Detached,
}

impl TabStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Waiting => "waiting for the main turn",
            Self::Running(_) => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Detached => "no longer available",
        }
    }
}

impl Tabs {
    pub(super) fn has_room(&self) -> bool {
        self.side_tabs.len() < MAX_SIDE_TABS
    }

    pub(super) fn has_side_tabs(&self) -> bool {
        !self.side_tabs.is_empty()
    }

    pub(super) fn open_btw(
        &mut self,
        question: String,
        updates: Receiver<AgentViewEvent>,
        transcript: Transcript,
    ) {
        self.next_btw += 1;
        let mut state = ViewState::default();
        state.push_unit(RenderUnit::Prompt(question));
        self.push(SideTab {
            title: format!("BTW {}", self.next_btw),
            thinking_label: thinking_label(self.next_btw),
            updates: Some(TabUpdates::Btw(updates)),
            subagent: None,
            state,
            transcript,
            viewport: 0,
            status: TabStatus::Waiting,
        });
    }

    pub(super) fn select_subagent(&mut self, id: &str) -> bool {
        if let Some(index) = self.side_tabs.iter().position(|tab| {
            tab.subagent
                .as_ref()
                .is_some_and(|composer| composer.id == id)
        }) {
            self.selected = index + 1;
            true
        } else {
            false
        }
    }

    pub(super) fn open_subagent(
        &mut self,
        id: String,
        title: String,
        feed: SubagentTranscript,
        transcript: Transcript,
        mut input: Input,
    ) {
        input.seed(feed.history.iter().filter_map(|event| match event {
            AgentViewEvent::Prompt(text) => Some(text.clone()),
            _ => None,
        }));
        let mut tab = SideTab {
            title,
            thinking_label: thinking_label(1),
            updates: Some(TabUpdates::Subagent(feed.updates)),
            subagent: Some(SubagentComposer { id, input }),
            state: ViewState::default(),
            transcript,
            viewport: 0,
            status: TabStatus::Waiting,
        };
        for event in feed.history {
            tab.apply_update(Some(event));
        }
        self.push(tab);
    }

    fn push(&mut self, tab: SideTab) {
        self.side_tabs.push(tab);
        self.selected = self.side_tabs.len();
    }

    pub(super) fn active(&mut self) -> Option<&mut SideTab> {
        self.selected
            .checked_sub(1)
            .and_then(|index| self.side_tabs.get_mut(index))
    }

    pub(super) fn is_main(&self) -> bool {
        self.selected == 0
    }

    pub(super) fn show_main(&mut self) {
        self.selected = 0;
    }

    pub(super) fn cycle(&mut self) {
        self.selected = (self.selected + 1) % (self.side_tabs.len() + 1);
    }

    pub(super) fn close_active(&mut self) {
        if let Some(index) = self.selected.checked_sub(1) {
            // Drops the view subscription; only /btw ties request lifetime to it.
            self.side_tabs.remove(index);
            self.show_main();
        }
    }

    pub(super) fn close_subagent_tabs(&mut self) {
        let mut index = 0;
        let mut selected = 0;
        let mut remaining = 0;
        self.side_tabs.retain(|tab| {
            index += 1;
            if tab.subagent.is_some() {
                return false;
            }
            remaining += 1;
            if index == self.selected {
                selected = remaining;
            }
            true
        });
        self.selected = selected;
        self.hitboxes.clear();
    }

    pub(super) fn click(&mut self, x: u16, y: u16) -> bool {
        if let Some(&(_, index)) = self
            .hitboxes
            .iter()
            .find(|(area, _)| y == area.y && x >= area.x && x < area.right())
        {
            self.selected = index;
            return true;
        }
        false
    }

    /// Await updates for visible and hidden tabs, rotating fairly among them.
    pub(super) async fn next_update(&mut self) -> (usize, Option<AgentViewEvent>) {
        poll_fn(|cx| {
            let count = self.side_tabs.len();
            for offset in 0..count {
                let index = (self.next_poll + offset) % count;
                if let Some(updates) = &mut self.side_tabs[index].updates
                    && let Poll::Ready(event) = updates.poll_recv(cx)
                {
                    return Poll::Ready((index, event));
                }
            }
            Poll::Pending
        })
        .await
    }

    pub(super) fn apply_updates(&mut self, index: usize, first: Option<AgentViewEvent>) {
        self.next_poll = index + 1;
        let tab = &mut self.side_tabs[index];
        tab.apply_update(first);
        // Bound the batch so a fast stream can't starve keyboard input.
        for _ in 0..63 {
            let Some(updates) = &mut tab.updates else {
                break;
            };
            let Ok(event) = updates.try_recv() else { break };
            tab.apply_update(Some(event));
        }
    }

    pub(super) fn render_bar(&mut self, frame: &mut Frame, area: Rect) -> Rect {
        self.hitboxes.clear();
        if self.side_tabs.is_empty() || area.height < 2 {
            return area;
        }
        let gap = u16::from(area.height >= 8);
        let [_, bar, _, body] = Layout::vertical([
            Constraint::Length(gap),
            Constraint::Length(1),
            Constraint::Length(gap),
            Constraint::Min(0),
        ])
        .areas(area);
        let bar = padded(bar);
        let selected_style = Style::default().fg(Color::Black).bg(Color::Cyan);
        let mut labels = vec![" Main ".to_owned()];
        labels.extend(self.side_tabs.iter().map(|tab| format!(" {} ", tab.title)));
        let mut start = 0;
        let mut through_selected = labels[..=self.selected]
            .iter()
            .map(|label| label.width())
            .sum::<usize>()
            + self.selected; // one column of space between adjacent tabs
        while through_selected > usize::from(bar.width) && start < self.selected {
            through_selected -= labels[start].width() + 1;
            start += 1;
        }
        let mut x = bar.x;
        let mut spans = Vec::new();
        for (index, label) in labels.into_iter().enumerate().skip(start) {
            if index > start {
                spans.push(Span::raw(" "));
                x = x.saturating_add(1);
            }
            let width = (label.width() as u16).min(bar.right().saturating_sub(x));
            if width == 0 {
                break;
            }
            self.hitboxes.push((Rect::new(x, bar.y, width, 1), index));
            x += width;
            let style = if index == self.selected {
                selected_style
            } else {
                Style::default().fg(Color::Gray)
            };
            spans.push(Span::styled(label, style));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), bar);
        body
    }
}

impl SideTab {
    fn apply_update(&mut self, event: Option<AgentViewEvent>) {
        let Some(event) = event else {
            self.updates = None;
            self.state.turn_in_progress = false;
            if self.subagent.is_some() {
                self.status = TabStatus::Detached;
            } else if matches!(self.status, TabStatus::Waiting | TabStatus::Running(_)) {
                self.status = TabStatus::Failed;
                self.state.push_unit(RenderUnit::Err(
                    "The transcript stream closed unexpectedly".into(),
                ));
            }
            return;
        };
        match &event {
            AgentViewEvent::Prompt(_) if self.subagent.is_some() => {
                self.status = TabStatus::Waiting;
            }
            AgentViewEvent::TurnStart => self.status = TabStatus::Running(Instant::now()),
            AgentViewEvent::TurnFinished { completed, error } => {
                self.status = if *completed {
                    TabStatus::Done
                } else {
                    TabStatus::Failed
                };
                if let Some(error) = error {
                    self.state.push_unit(RenderUnit::Err(error.clone()));
                }
            }
            _ => {}
        }
        if let Err(error) = reduce_view_event(&mut self.state, event) {
            tracing::warn!(event = "ui.side_tab.update_failed", %error);
        }
    }

    pub(super) fn can_submit(&self) -> bool {
        self.updates.is_some() && matches!(self.status, TabStatus::Done | TabStatus::Failed)
    }

    pub(super) fn mark_submitted(&mut self) {
        self.status = TabStatus::Waiting;
        self.transcript.pin();
    }

    pub(super) fn render(&mut self, frame: &mut Frame, area: Rect, spinner: usize, chase: usize) {
        let area = padded(area);
        let running = match self.status {
            TabStatus::Running(started) => Some(started.elapsed()),
            _ => None,
        };
        let gap = u16::from(area.height >= 6);
        let has_indicator = running.is_some() && area.height >= 3;
        let composer_height = self
            .subagent
            .as_ref()
            .filter(|_| self.updates.is_some())
            .map_or(0, |composer| {
                composer
                    .input
                    .height(area.width)
                    .min(area.height.saturating_sub(3))
            });
        let [body, _, indicator, composer_area, footer] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(gap),
            Constraint::Length(u16::from(has_indicator)),
            Constraint::Length(composer_height),
            Constraint::Length(1),
        ])
        .areas(area);
        self.viewport = body.height;
        self.transcript.sync(&self.state, body.width as usize);
        frame.render_widget(
            Paragraph::new(self.transcript.visible(body.height as usize).to_vec()),
            body,
        );
        self.transcript.render_images(frame, body);
        if has_indicator {
            frame.render_widget(
                Paragraph::new(turn_spinner(
                    self.thinking_label,
                    spinner,
                    chase,
                    running,
                    self.state.turn_tokens,
                    "",
                )),
                indicator,
            );
        }
        if composer_height > 0
            && let Some(composer) = &mut self.subagent
        {
            composer.input.render(frame, composer_area);
        }
        let footer_text = if self.subagent.is_some() {
            let status = match self.status {
                TabStatus::Waiting => "starting…",
                TabStatus::Done => "idle · Alt+Enter to send",
                TabStatus::Failed if self.updates.is_some() => "failed · Alt+Enter to retry",
                _ => self.status.label(),
            };
            format!("Subagent · {status}  |  Esc Main  Ctrl+T Next  Ctrl+W Close")
        } else {
            format!(
                "Read-only · {}  |  Esc Main  Ctrl+T Next  Ctrl+W Close",
                self.status.label()
            )
        };
        frame.render_widget(
            Paragraph::new(footer_text).style(Style::default().fg(Color::Gray)),
            footer,
        );
    }
}

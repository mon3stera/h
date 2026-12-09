//! Questions from the agent: the pending answer, and the box that asks it.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph},
};
use tokio::sync::oneshot;

use h_core::interaction::{AskAnswer, Request};

use crate::choice_list::{ChoiceItem, ChoiceList, ChoiceOutcome};

use super::App;

/// The two rules and the question line around a set of options.
const ASK_FRAME: u16 = 3;

/// A question from the agent, and the channel it is waiting on.
pub(super) struct Asking {
    question: String,
    pub(super) list: ChoiceList,
    reply: oneshot::Sender<AskAnswer>,
}

impl App {
    pub(super) fn is_asking(&self) -> bool {
        self.asking.is_some()
    }

    /// Puts a question on screen, offering the agent's options plus a row for an
    /// answer it did not think of.
    pub(super) fn begin_ask(&mut self, request: Request) {
        let Request::Ask { question, reply } = request;
        self.tabs.show_main();

        let mut items = question
            .options
            .iter()
            .map(|option| match &option.description {
                Some(description) => {
                    ChoiceItem::described(option.label.clone(), description.clone())
                }
                None => ChoiceItem::choice(option.label.clone()),
            })
            .collect::<Vec<_>>();

        // The offered options are never the only answers available.
        items.push(ChoiceItem::free_text("something else"));

        self.asking = Some(Asking {
            question: question.question,
            list: ChoiceList::new(items),
            reply,
        });
    }

    pub(super) fn answer(&mut self, outcome: ChoiceOutcome) {
        let Some(asking) = self.asking.take() else {
            return;
        };

        let answer = match outcome {
            ChoiceOutcome::Choice { index, label } => AskAnswer::Option { index, label },
            ChoiceOutcome::FreeText { text, .. } => AskAnswer::FreeText(text),
        };

        if asking.reply.send(answer).is_err() {
            tracing::warn!(event = "ui.ask.reply_failed", error_class = "caller_gone",);
        }
    }
}

impl Asking {
    /// A rule, the question, and one row per option.
    pub(super) fn height(&self) -> u16 {
        ASK_FRAME + self.list.len() as u16
    }
}

pub(super) fn render_ask(frame: &mut Frame, area: Rect, asking: &mut Asking) {
    let block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray));
    let inner = block.inner(area);

    frame.render_widget(block, area);

    let [question, options] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            asking.question.clone(),
            Style::default().fg(Color::Cyan),
        ))),
        question,
    );
    asking.list.render(frame, options);
}

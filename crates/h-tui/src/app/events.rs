//! Folding the agent's view events into the app state.

use std::time::Instant;

use tokio::sync::mpsc::UnboundedReceiver;

use h_core::event::AgentViewEvent;

use crate::ui::{RenderUnit, reduce_view_event};

use super::App;

impl App {
    pub(super) fn handle_agent_event(&mut self, event: AgentViewEvent) {
        match &event {
            AgentViewEvent::TurnStart => {
                self.started = Some(Instant::now());
                self.turn_number = self.turn_number.wrapping_add(1);
                self.turn_start_unit = self.state.units.len();
                // Each turn opens with the whole word plain before the gray
                // wave starts moving through it.
                self.chase = 0;
            }
            AgentViewEvent::TurnFinished { completed, .. } => {
                // A cancelled `ask` keeps its reply sender alive until the
                // agent has observed cancellation and written the interrupted
                // tool result. Dropping it earlier could race into an ordinary
                // "question dismissed" result instead.
                self.asking = None;

                if let Some(started) = self.started.take()
                    && *completed
                {
                    self.state
                        .push_unit(RenderUnit::Done(started.elapsed(), self.state.turn_tokens));
                }
            }
            AgentViewEvent::SessionStarted => {
                self.tabs.close_subagent_tabs();
                self.started = None;
                self.asking = None;
                self.pending_command = None;
                self.input.reset();
                self.command_menu.reset();
                self.transcript.pin();
            }
            AgentViewEvent::SessionForked { .. } => {
                self.tabs.close_subagent_tabs();
                self.transcript.pin();
            }
            AgentViewEvent::CommandFinished(command) if self.pending_command == Some(*command) => {
                self.pending_command = None;
            }
            _ => {}
        }

        if reduce_view_event(&mut self.state, event).is_err() {
            tracing::error!(
                event = "ui.view_event.failed",
                operation = "reduce_view_event",
                error_class = "view_event_parse_error"
            );
        }
    }

    /// Folds everything already queued into the view before drawing again. Text
    /// deltas are cheap to reduce, while rebuilding the transcript for each one
    /// is not; draining here also makes rapidly superseded token counts latest-win.
    pub(super) fn handle_ready_events(
        &mut self,
        first: AgentViewEvent,
        events: &mut UnboundedReceiver<AgentViewEvent>,
    ) {
        self.handle_agent_event(first);

        while let Ok(event) = events.try_recv() {
            self.handle_agent_event(event);
        }
    }
}

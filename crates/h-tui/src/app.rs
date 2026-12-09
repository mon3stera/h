use std::{sync::Arc, time::Instant};

use futures::StreamExt;
use h_subagent::SubagentManager;
use ratatui::{
    DefaultTerminal,
    crossterm::event::{Event, EventStream},
    layout::Rect,
};
use ratatui_image::picker::Picker;
use tokio::sync::mpsc::{Receiver, Sender, UnboundedReceiver};

use h_core::{
    command::Command,
    event::{AgentCommand, AgentViewEvent},
    interaction::Request,
};

use crate::{command::CommandMenu, input::Input, transcript::Transcript, ui::ViewState};

mod ask;
mod events;
mod keys;
mod render;
mod sidebar;
mod status;
mod tabs;
mod terminal;

#[cfg(test)]
mod tests;

use ask::Asking;
use status::SPINNER_PERIOD;
use terminal::{enter, leave};

/// Runs the conversation view until the user quits.
///
/// Returns once Ctrl+C is pressed or the agent's event channel closes, at which
/// point dropping `commands` tells the worker to cancel, archive, and stop.
pub async fn run(
    commands: Sender<AgentCommand>,
    mut events: UnboundedReceiver<AgentViewEvent>,
    // Questions the agent is waiting on, each carrying the channel to answer on.
    mut requests: Receiver<Request>,
    // What a resumed session already asked, so recall reaches back into it.
    history: Vec<String>,
    context_window: usize,
    subagents: Option<Arc<SubagentManager>>,
) -> anyhow::Result<()> {
    let (mut terminal, picker) = enter()?;
    let outcome = drive(
        &mut terminal,
        picker,
        commands,
        &mut events,
        &mut requests,
        history,
        context_window,
        subagents,
    )
    .await;

    leave();
    outcome
}

async fn drive(
    terminal: &mut DefaultTerminal,
    picker: Picker,
    commands: Sender<AgentCommand>,
    events: &mut UnboundedReceiver<AgentViewEvent>,
    requests: &mut Receiver<Request>,
    history: Vec<String>,
    context_window: usize,
    subagents: Option<Arc<SubagentManager>>,
) -> anyhow::Result<()> {
    let mut app = App {
        context_window,
        subagents,
        transcript: Transcript::new(picker.clone()),
        input: Input::new(picker),
        ..App::default()
    };

    app.input.seed(history);
    let mut keys = EventStream::new();
    let mut spinner = tokio::time::interval(SPINNER_PERIOD);

    spinner.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        terminal.draw(|frame| app.render(frame))?;

        tokio::select! {
            key = keys.next() => match key {
                Some(Ok(Event::Key(key))) => {
                    if app.handle_key(key, &commands).await == Flow::Quit {
                        return Ok(());
                    }
                }
                Some(Ok(Event::Mouse(mouse))) => app.handle_mouse(mouse),
                Some(Ok(Event::Paste(text))) => app.handle_paste(&text),
                // A closed input stream leaves nothing to drive the view.
                None => return Ok(()),
                _ => {}
            },
            event = events.recv() => match event {
                Some(event) => app.handle_ready_events(event, events),
                None => return Ok(()),
            },
            // Guarded: pulling a second question while one is unanswered would
            // strand the first, and the agent would wait on it forever.
            request = requests.recv(), if !app.is_asking() => {
                if let Some(request) = request {
                    app.begin_ask(request);
                }
            }
            (tab, event) = app.tabs.next_update() => app.tabs.apply_updates(tab, event),
            _ = spinner.tick() => app.advance_spinner(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Flow {
    Continue,
    Quit,
}

#[derive(Default)]
struct App {
    state: ViewState,
    transcript: Transcript,
    input: Input,
    command_menu: CommandMenu,
    /// A submitted slash command awaiting its completion boundary. Keeping the
    /// input disabled prevents prompts and commands from being queued behind a
    /// context mutation whose result they cannot yet observe.
    pending_command: Option<Command>,
    /// Set while the agent is blocked on an answer. The prompt box steps aside
    /// for it, because nothing else can move until the question is settled.
    asking: Option<Asking>,
    spinner: usize,
    /// Animation frame relative to the start of the main turn.
    chase: usize,
    turn_number: usize,
    turn_start_unit: usize,
    /// The transcript's height on the last draw, so scroll keys know the page
    /// size before the next one.
    viewport: u16,
    /// When the running turn began. A turn spans every provider request its tool
    /// calls set off, so this is not reset between them.
    started: Option<Instant>,
    context_window: usize,
    show_sidebar: bool,
    tabs: tabs::Tabs,
    subagents: Option<Arc<SubagentManager>>,
    subagent_rows: Vec<(Rect, String)>,
}

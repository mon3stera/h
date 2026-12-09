//! Keyboard, mouse, and paste handling, and sending what the user submits.

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use tokio::sync::mpsc::Sender;

use h_core::{
    command::{Command, btw_argument},
    event::AgentCommand,
    input::UserInput,
};

use crate::{
    choice_list::ChoiceEvent,
    clipboard::{self, Content as ClipboardContent},
    command::CommandEvent,
    input::Input,
    ui::RenderUnit,
};

use super::{App, Flow};

/// How far the transcript moves for one page key.
const PAGE: isize = 10;

/// Rows per notch of the wheel.
const WHEEL_STEP: isize = 3;

impl App {
    pub(super) async fn handle_key(
        &mut self,
        key: KeyEvent,
        commands: &Sender<AgentCommand>,
    ) -> Flow {
        if key.kind == KeyEventKind::Release {
            return Flow::Continue;
        }

        // Quitting outranks the question; the agent learns the answer was
        // abandoned when the reply channel closes with the process.
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Flow::Quit;
        }

        // Ctrl+O toggles compact/verbose tool presentations anywhere in the session.
        if key.code == KeyCode::Char('o') && key.modifiers.contains(KeyModifiers::CONTROL) {
            match self.tabs.active() {
                Some(tab) => tab.state.toggle_verbose(),
                None => self.state.toggle_verbose(),
            }

            return Flow::Continue;
        }

        // The sidebar describes the main conversation only.
        if key.code == KeyCode::Char('g') && key.modifiers == KeyModifiers::CONTROL {
            if self.tabs.is_main() && key.kind == KeyEventKind::Press {
                self.show_sidebar = !self.show_sidebar;
            }

            return Flow::Continue;
        }

        if self.asking.is_some() && key.code == KeyCode::Esc {
            // Keep an outstanding ask alive until TurnFinished so cancellation
            // wins over its reply channel closing; the agent can then record
            // the canonical interrupted ToolResult.
            self.cancel(commands).await;

            return Flow::Continue;
        }

        // An unanswered question owns the keyboard.
        if let Some(asking) = &mut self.asking {
            match asking.list.handle_key(key) {
                ChoiceEvent::Idle => {}
                ChoiceEvent::Submitted(outcome) => self.answer(outcome),
                // Dropping the reply channel is how the tool hears "dismissed".
                ChoiceEvent::Dismissed => self.asking = None,
            }

            return Flow::Continue;
        }

        if key.code == KeyCode::Char('t')
            && key.modifiers == KeyModifiers::CONTROL
            && self.tabs.has_side_tabs()
        {
            if key.kind == KeyEventKind::Press {
                self.tabs.cycle();
            }
            return Flow::Continue;
        }

        if !self.tabs.is_main() {
            if key.code == KeyCode::Esc
                && self.tabs.active().is_some_and(|tab| {
                    tab.subagent
                        .as_ref()
                        .is_some_and(|composer| composer.input.attachments_focused())
                })
            {
                self.handle_tab_key(key).await;
                return Flow::Continue;
            }
            match key.code {
                KeyCode::Esc => self.tabs.show_main(),
                KeyCode::Char('w') if key.modifiers == KeyModifiers::CONTROL => {
                    self.tabs.close_active();
                }
                _ => self.handle_tab_key(key).await,
            }
            return Flow::Continue;
        }

        if self.pending_command.is_some() {
            if key.code == KeyCode::Esc {
                self.cancel(commands).await;
            }

            return Flow::Continue;
        }

        if key.code == KeyCode::Char('v') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.paste_clipboard().await;

            return Flow::Continue;
        }

        self.update_command_menu();

        match self.command_menu.handle_key(key) {
            CommandEvent::Ignored => {}
            CommandEvent::Consumed => return Flow::Continue,
            CommandEvent::Complete(text) => {
                self.input.replace(text);
                self.command_menu.update(text);

                return Flow::Continue;
            }
            CommandEvent::Submit(text) => {
                self.input.replace(text);

                if let Some(input) = self.input.take() {
                    self.command_menu.reset();
                    self.submit(input, commands).await;
                }

                return Flow::Continue;
            }
        }

        if key.code == KeyCode::Esc && self.input.attachments_focused() {
            self.input.handle_key(key);

            return Flow::Continue;
        }

        if key.code == KeyCode::Esc {
            self.cancel(commands).await;

            return Flow::Continue;
        }

        let page = self.viewport as isize;

        let turn_jump = key.modifiers.intersects(
            KeyModifiers::SUPER | KeyModifiers::META | KeyModifiers::ALT | KeyModifiers::CONTROL,
        );

        match key.code {
            KeyCode::PageUp => self.transcript.scroll(-page, self.viewport as usize),
            KeyCode::PageDown => self.transcript.scroll(page, self.viewport as usize),
            // Cmd/Alt/Ctrl + Up/Down jump directly between turn final outputs.
            KeyCode::Up if turn_jump => {
                self.transcript.jump_prev_turn(self.viewport as usize);
            }
            KeyCode::Down if turn_jump => {
                self.transcript.jump_next_turn(self.viewport as usize);
            }
            // Plain Up and Down belong to the prompt box; scrolling takes Shift.
            KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.transcript.scroll(-PAGE, self.viewport as usize);
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.transcript.scroll(PAGE, self.viewport as usize);
            }
            _ => {
                if let Some(input) = self.input.handle_key(key) {
                    self.submit(input, commands).await;
                }

                self.update_command_menu();
            }
        }

        Flow::Continue
    }

    async fn handle_tab_key(&mut self, key: KeyEvent) {
        let Some(tab) = self.tabs.active() else {
            return;
        };
        let height = usize::from(tab.viewport);
        let read_only = tab.subagent.is_none();
        let can_submit = tab.can_submit();
        match key.code {
            KeyCode::PageUp => tab.transcript.scroll(-(height as isize), height),
            KeyCode::PageDown => tab.transcript.scroll(height as isize, height),
            KeyCode::Up if read_only => tab.transcript.scroll(-1, height),
            KeyCode::Down if read_only => tab.transcript.scroll(1, height),
            KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                tab.transcript.scroll(-PAGE, height);
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                tab.transcript.scroll(PAGE, height);
            }
            KeyCode::End if read_only => tab.transcript.pin(),
            _ => {
                let Some(composer) = &mut tab.subagent else {
                    return;
                };
                if key.code == KeyCode::Char('v') && key.modifiers == KeyModifiers::CONTROL {
                    match clipboard::read().await {
                        Ok(ClipboardContent::Image(image)) => composer.input.add_image(image),
                        Ok(ClipboardContent::Text(text)) => composer.input.insert_text(&text),
                        Err(error) => tab
                            .state
                            .push_unit(RenderUnit::Err(format!("Clipboard: {error}"))),
                    }
                } else if Input::is_submit_key(key) {
                    // Let users draft while a turn runs, but keep the draft
                    // intact until this actor actually accepts it.
                    if can_submit && let Some(manager) = &self.subagents {
                        let prompt = composer.input.current();
                        if !prompt.is_empty() {
                            match manager.send_user_prompt(&composer.id, prompt) {
                                Ok(_) => {
                                    composer.input.take();
                                    tab.mark_submitted();
                                }
                                Err(error) => {
                                    tab.state.push_unit(RenderUnit::Err(error.to_string()));
                                    tab.transcript.pin();
                                }
                            }
                        }
                    }
                } else {
                    composer.input.handle_key(key);
                }
            }
        }
    }

    async fn submit(&mut self, input: UserInput, commands: &Sender<AgentCommand>) {
        if self.pending_command.is_some() {
            tracing::warn!(event = "ui.submission_blocked", reason = "command_pending",);

            return;
        }

        let text = input.text();
        if let Some(question) = btw_argument(&text) {
            if input.has_images() {
                self.state.push_unit(RenderUnit::Err(
                    "/btw accepts a text question without attachments".into(),
                ));
                self.transcript.pin();
            } else if question.is_empty() {
                self.state
                    .push_unit(RenderUnit::Err("Usage: /btw <question>".into()));
                self.transcript.pin();
            } else if !self.tabs.has_room() {
                self.state
                    .push_unit(RenderUnit::Err("Close a tab before opening another".into()));
                self.transcript.pin();
            } else {
                let (updates, receiver) = tokio::sync::mpsc::channel(64);
                let command = AgentCommand::Btw {
                    question: question.to_owned(),
                    updates,
                };
                if commands.send(command).await.is_ok() {
                    self.tabs.open_btw(
                        question.to_owned(),
                        receiver,
                        self.transcript.empty_sibling(),
                    );
                } else {
                    self.state
                        .push_unit(RenderUnit::Err("The agent is not available".into()));
                    self.transcript.pin();
                }
            }
            return;
        }
        if !input.has_images()
            && let Some(command) = Command::parse(&text)
        {
            tracing::info!(event = "ui.command_submitted", command = command.label());

            match commands.send(AgentCommand::Run(command)).await {
                Ok(()) => self.pending_command = Some(command),
                Err(_) => {
                    tracing::warn!(
                        event = "ui.command_send.failed",
                        operation = "command_channel_send",
                        error_class = "command_channel_closed"
                    );
                }
            }

            return;
        }

        if !input.has_images()
            && let Some(hint) = Command::usage_hint(&text)
        {
            self.state.push_unit(RenderUnit::Err(hint.to_owned()));
            self.transcript.pin();
            return;
        }

        // Echo it locally: nothing on the event bus carries the user's own turn
        // back to the view.
        self.state.push_unit(RenderUnit::Prompt(input.display()));

        // A prompt is why the newest output matters, so follow it again.
        self.transcript.pin();

        tracing::info!(event = "ui.prompt_submitted");

        if commands.send(AgentCommand::Prompt(input)).await.is_err() {
            tracing::warn!(
                event = "ui.prompt_send.failed",
                operation = "prompt_channel_send",
                error_class = "prompt_channel_closed"
            );
        }
    }

    async fn paste_clipboard(&mut self) {
        match clipboard::read().await {
            Ok(ClipboardContent::Image(image)) => self.input.add_image(image),
            Ok(ClipboardContent::Text(text)) => self.input.insert_text(&text),
            Err(error) => {
                self.state
                    .push_unit(RenderUnit::Err(format!("Clipboard: {error}")));
                self.transcript.pin();
            }
        }

        self.update_command_menu();
    }

    pub(super) fn handle_paste(&mut self, text: &str) {
        if self.asking.is_some() {
            return;
        }
        if let Some(tab) = self.tabs.active() {
            if let Some(composer) = &mut tab.subagent {
                composer.input.insert_text(text);
            }
            return;
        }
        if self.pending_command.is_some() {
            return;
        }

        self.input.insert_text(text);
        self.update_command_menu();
    }

    fn update_command_menu(&mut self) {
        if self.input.has_images() {
            self.command_menu.reset();
        } else {
            self.command_menu.update(&self.input.text());
        }
    }

    async fn cancel(&self, commands: &Sender<AgentCommand>) {
        tracing::info!(event = "ui.turn_cancel_requested");

        if commands.send(AgentCommand::Cancel).await.is_err() {
            tracing::warn!(
                event = "ui.turn_cancel_send.failed",
                operation = "command_channel_send",
                error_class = "command_channel_closed"
            );
        }
    }

    fn open_subagent(&mut self, id: &str) {
        let Some(manager) = &self.subagents else {
            return;
        };
        if self.tabs.select_subagent(id) {
            return;
        }
        let result = (|| {
            anyhow::ensure!(self.tabs.has_room(), "Close a tab before opening another");
            let summary = self
                .state
                .subagents
                .iter()
                .find(|agent| agent.id == id)
                .ok_or_else(|| anyhow::anyhow!("Subagent is no longer available"))?;
            let title: String = summary.name.chars().take(24).collect();
            let feed = manager.subscribe_transcript(id)?;
            self.tabs.open_subagent(
                id.to_owned(),
                title,
                feed,
                self.transcript.empty_sibling(),
                self.input.empty_sibling(),
            );
            Ok::<_, anyhow::Error>(())
        })();
        if let Err(error) = result {
            self.state.push_unit(RenderUnit::Err(error.to_string()));
            self.transcript.pin();
        }
    }

    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.asking.is_none() && mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            if self.tabs.click(mouse.column, mouse.row) {
                return;
            }
            if self.tabs.is_main()
                && let Some((_, id)) = self.subagent_rows.iter().find(|(row, _)| {
                    mouse.row == row.y && mouse.column >= row.x && mouse.column < row.right()
                })
            {
                let id = id.clone();
                self.open_subagent(&id);
                return;
            }
        }
        if let Some(tab) = self.tabs.active()
            && let Some(composer) = &mut tab.subagent
            && composer.input.handle_mouse(mouse)
        {
            return;
        }
        if self.tabs.is_main()
            && self.asking.is_none()
            && self.pending_command.is_none()
            && self.input.handle_mouse(mouse)
        {
            self.update_command_menu();

            return;
        }

        let step = match mouse.kind {
            MouseEventKind::ScrollUp => -WHEEL_STEP,
            MouseEventKind::ScrollDown => WHEEL_STEP,
            _ => return,
        };

        match self.tabs.active() {
            Some(tab) => tab.transcript.scroll(step, tab.viewport as usize),
            None => self.transcript.scroll(step, self.viewport as usize),
        }
    }
}

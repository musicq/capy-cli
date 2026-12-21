mod approval;
mod clipboard;
mod header;
mod highlight;
mod history;
mod input;
mod messages;
mod model_label;
mod model_picker;
mod permission;
mod pointer;
mod theme;
mod toast;
mod turn;

use std::io;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseEvent,
    MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    BeginSynchronizedUpdate, EndSynchronizedUpdate, supports_keyboard_enhancement,
};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::{DefaultTerminal, Frame};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::agent::{self, AgentEvent};
use crate::attachment::{self, Attachment};
use crate::llm::{self, Message, Model, ToolResult, UserContent};
use crate::prompt::SessionPrompt;
use approval::{ApprovalPrompt, Choice};
use clipboard::Clipboard;
use header::{Header, Splash};
use history::History;
use input::{InputBox, Submission};
use messages::{MessageList, MouseResult, Role};
use model_label::{ModelLabel, ModelName};
use model_picker::{KeyStatus, ModelPicker, PickerAction, PickerRow};
use permission::{PermissionBadge, PermissionMode};
use pointer::Pointer;
use theme::{ACCENT, MUTED};
use toast::{Toast, ToastKind};
use turn::TurnView;

/// The only function the ui module exposes
pub fn run() -> io::Result<()> {
    let mut app = App::new()?;
    ratatui::run(|terminal| {
        // In normal mode the terminal sends the same byte for Enter and Shift+Enter, so the program can't tell them apart.
        // Terminals that support the kitty keyboard protocol (kitty, Ghostty, WezTerm, recent iTerm2...) can turn on
        // "disambiguate" mode, so Shift+Enter carries SHIFT. It must be turned off before exiting, to restore the terminal
        let enhanced = supports_keyboard_enhancement().unwrap_or(false);
        if enhanced {
            execute!(
                io::stdout(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
        }
        // Have the terminal send mouse events (including the wheel) to us instead of handling them itself.
        // Side effect: the terminal's native drag selection is taken over; in Zed hold Shift while dragging to select text
        execute!(io::stdout(), EnableMouseCapture)?;
        // Without this, pasted text arrives as plain key presses, and newlines in it would send like Enter.
        // With bracketed paste on, the terminal wraps the whole paste in a pair of markers and crossterm gets one
        // Event::Paste(the whole text)
        execute!(io::stdout(), EnableBracketedPaste)?;

        let result = app.run(terminal);

        // Hand the pointer shape back to the terminal too
        Pointer::Reset.apply()?;
        execute!(io::stdout(), DisableBracketedPaste)?;
        execute!(io::stdout(), DisableMouseCapture)?;
        if enhanced {
            execute!(io::stdout(), PopKeyboardEnhancementFlags)?;
        }
        result
    })
}

struct App {
    messages: MessageList,
    input: InputBox,
    /// The mouse pointer currently requested from the terminal; only re-sent when it changes
    pointer: Pointer,
    clipboard: Clipboard,
    /// The notification in the top right corner ("Copied")
    toast: Toast,
    exit: bool,

    /// The conversation history sent to the model. Kept apart from messages (what's on screen):
    /// the screen may show error notices, the /md demo and other things that shouldn't go to the model
    history: Vec<Message>,
    /// Frozen session-start environment and project guidance; re-rendered only for the active model
    prompt: SessionPrompt,
    /// What the user sent before in this project, for Up/Down in the input box. Not the conversation (that's history)
    inputs: History,
    registry: &'static llm::Registry,
    /// The current model. Switching models only changes this; no other code needs to change
    model: &'static Model,
    /// Whether to ask the user before changing files or running commands
    permission: PermissionMode,
    /// The permission badge on the input box's bottom border: click to switch modes, hover for the shortcut
    permission_badge: PermissionBadge,
    /// The current model on the input box's bottom border, left of the badge: click to open the model picker
    model_label: ModelLabel,
    /// The model picker, shown in place of the input box after /model or a click on the model label. None = closed
    picker: Option<ModelPicker>,
    /// tokio runtime: network requests are async and run on it.
    /// The UI loop itself stays synchronous and just hands requests to it to run on background threads
    runtime: tokio::runtime::Runtime,
    /// The turn that's running. None = idle, a new message can be sent
    running: Option<RunningTurn>,
    /// How the running turn is shown
    turn: TurnView,
    /// The thinking seconds drawn last time; only redraw when it changes
    drawn_thinking: Option<u64>,
    /// The startup animation that draws the header at the top of the message area
    splash: Splash,
    /// The working directory as the header shows it (home as ~). Fixed for the session
    header_dir: String,
}

/// An agent turn running in the background
struct RunningTurn {
    /// The agent tells the UI loop what happens through this. A new channel per turn:
    /// on cancel it's dropped, so whatever the cancelled task still sends goes nowhere and can't mix with the next turn
    events: Receiver<AgentEvent>,
    /// Handle of the background task; abort() can stop it midway
    handle: JoinHandle<()>,
    /// The agent is waiting for the user's approval
    approval: Option<Approval>,
    /// Keep the grant across model requests, but drop it with the turn on completion or cancellation.
    allow_file_changes: bool,
}

impl RunningTurn {
    fn new(events: Receiver<AgentEvent>, handle: JoinHandle<()>) -> Self {
        Self {
            events,
            handle,
            approval: None,
            allow_file_changes: false,
        }
    }
}

/// An approval waiting for the user's answer
struct Approval {
    /// Which tool call
    call_id: String,
    /// The sender to answer with
    reply: oneshot::Sender<bool>,
    /// The panel shown in place of the input box
    prompt: ApprovalPrompt,
}

impl App {
    fn new() -> io::Result<Self> {
        Self::with_registry(&llm::REGISTRY)
    }

    fn with_registry(registry: &'static llm::Registry) -> io::Result<Self> {
        let prompt = SessionPrompt::capture();
        // Tests build whole Apps; they must never read or write the real ~/.capy
        let path = if cfg!(test) {
            None
        } else {
            History::default_path()
        };
        let inputs = History::load(path, &prompt.project_dir());
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let header_dir = header::shown_dir(prompt.cwd(), home.as_deref());
        // No splash in tests (they look at the finished header), nor with CAPY_NO_SPLASH set to anything
        let splash =
            Splash::new(!cfg!(test) && header::splash_wanted(std::env::var_os("CAPY_NO_SPLASH")));
        let mut app = App {
            messages: MessageList::default(),
            input: InputBox::default(),
            pointer: Pointer::default(),
            clipboard: Clipboard::default(),
            toast: Toast::default(),
            exit: false,
            history: Vec::new(),
            prompt,
            inputs,
            registry,
            model: registry.startup(),
            permission: PermissionMode::default(),
            permission_badge: PermissionBadge::default(),
            model_label: ModelLabel::default(),
            picker: None,
            runtime: tokio::runtime::Runtime::new()?,
            running: None,
            turn: TurnView::default(),
            drawn_thinking: None,
            splash,
            header_dir,
        };
        if let Some(warning) = &registry.warning {
            app.messages.push(Role::Assistant, warning.clone());
        }
        app.update_header();
        Ok(app)
    }

    fn run(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        // Whether to redraw this round. While waiting for a reply we wake every 50ms; if nothing arrived, don't draw:
        // every draw makes ratatui show and move the cursor again, and drawing too often makes the cursor flicker
        let mut redraw = true;
        // The splash's clock starts now, right before the first draw
        self.splash.start();
        while !self.exit {
            // Auto-scroll while drag-selecting at the edge runs on time: check every round whether it's due.
            // It's here rather than only on "event wait timed out", because with the mouse moving events keep coming and the timeout never happens
            self.messages.on_tick();
            if self.receive_events() {
                redraw = true;
            }
            // A new splash frame is due, or the model changed: the header changed, draw it.
            // Waking on a timeout for a splash frame comes back here, so the frame is picked up before drawing
            if self.update_header() {
                redraw = true;
            }
            if redraw {
                draw(terminal, |frame| self.render(frame))?;
            }

            // If something is timed (a notification due to disappear, auto-scroll), wait at most until then:
            // with no event by then, go back to the top of the loop. Otherwise wait for the next event
            if let Some(timeout) = self.next_wakeup()
                && !event::poll(timeout)?
            {
                // Woke on a timeout: redraw if a notification is animating, auto-scroll is running or the thinking seconds changed;
                // if we only woke to check on the agent, don't draw yet
                redraw = self.toast.next_frame().is_some()
                    || self.messages.next_tick().is_some()
                    || self.turn.thinking_seconds() != self.drawn_thinking;
                continue;
            }
            redraw = true;

            // There are keyboard and mouse events now, handled separately with match
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => self.on_key(key),
                Event::Mouse(mouse) => self.on_mouse(mouse)?,
                Event::Paste(text) => self.on_paste(text),
                _ => {}
            }
        }
        Ok(())
    }

    /// The longest wait before waking up to redraw. None = nothing timed, wait for events
    fn next_wakeup(&self) -> Option<Duration> {
        // While waiting for a reply, wake every 50ms to check the channel.
        // That's the simplest approach; switching to tokio's select! later would wake us as soon as a reply arrives
        let waiting = self.running.is_some().then_some(Duration::from_millis(50));
        [
            self.toast.next_frame(),
            self.messages.next_tick(),
            waiting,
            self.splash.next_frame(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Bring the header up to date: the splash frame due now, the current model. Returns whether it changed
    fn update_header(&mut self) -> bool {
        let header = Header {
            model: self.model.id.to_string(),
            dir: self.header_dir.clone(),
            frame: self.splash.frame(),
        };
        self.messages.set_header(header)
    }

    fn on_key(&mut self, key: KeyEvent) {
        // Any key ends the splash, and is then handled as usual: a typed character still lands in the input box
        self.splash.skip();
        match key.code {
            // In raw mode the terminal doesn't turn Ctrl+C into an interrupt signal; it's an ordinary key: c + CONTROL
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => self.exit = true,
            // Shift+Tab switches the permission mode, any time, including while the approval panel is up.
            // crossterm reports Shift+Tab as a separate key, BackTab
            KeyCode::BackTab => self.set_permission(self.permission.toggle()),
            // While the agent waits for approval, keys go to the approval panel, not the input box
            _ if self.is_asking() => {
                if let Some(choice) = self.approval_mut().and_then(|a| a.prompt.handle_key(key)) {
                    self.answer(choice);
                }
            }
            // While the model picker is open, keys go to it; the input box keeps its text for when it closes
            _ if self.picker.is_some() => {
                if let Some(action) = self.picker.as_mut().and_then(|p| p.handle_key(key)) {
                    self.picked(action);
                }
            }
            // Ctrl+V pastes an image. ⌘V, handled by the terminal itself, only sends the clipboard's text;
            // when the clipboard holds an image the terminal sends nothing, so we ask the system clipboard ourselves
            KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.paste_clipboard()
            }
            // Esc while a turn is running: cancel
            KeyCode::Esc if self.running.is_some() => self.cancel(),
            // Page the message area. TextArea also uses PageUp/PageDown to scroll itself by default, so intercept them here
            KeyCode::PageUp => self.messages.page_up(),
            KeyCode::PageDown => self.messages.page_down(),
            // Plain Up/Down go through earlier inputs when the box is empty or showing one; otherwise they move the cursor
            KeyCode::Up | KeyCode::Down
                if key.modifiers.is_empty()
                    && self
                        .input
                        .recall(key.code == KeyCode::Up, self.inputs.entries()) => {}
            // All other keys go to the input box
            _ => {
                if let Some(submission) = self.input.handle_key(key) {
                    // Recorded when sent, even if send then refuses it (a reply still running): it was typed and sent
                    self.inputs.record(&submission.text);
                    self.send(submission);
                }
            }
        }
    }

    fn on_mouse(&mut self, mouse: MouseEvent) -> io::Result<()> {
        // Like a key, any mouse event ends the splash before it's handled
        self.splash.skip();
        // The permission badge sits on the input box's bottom border: click to switch modes, hover for the shortcut.
        // While the approval panel is up the badge isn't shown, its area is empty and it gets no clicks
        if self.permission_badge.handle_mouse(mouse) {
            self.set_permission(self.permission.toggle());
        }
        // The model label next to it: a click opens the model picker, like typing /model
        if self.model_label.handle_mouse(mouse) {
            self.open_picker();
        }
        // Both components need to see every mouse event (each updates its own hover state), so call them separately,
        // not as a || b, because then b isn't called when a returns true
        // The approval panel covers the input box's place; then the mouse belongs to the panel and the input box ignores it
        let used_by_input = if self.is_asking() {
            let choice = self
                .approval_mut()
                .and_then(|a| a.prompt.handle_mouse(mouse));
            if let Some(choice) = choice {
                self.answer(choice);
            }
            false
        } else if let Some(picker) = &mut self.picker {
            // The model picker covers the input box's place in the same way. The wheel over it scrolls its list,
            // not the message area
            let action = picker.handle_mouse(mouse);
            let over = picker.contains(Position::new(mouse.column, mouse.row));
            if let Some(action) = action {
                self.picked(action);
            }
            over
        } else {
            self.input.handle_mouse(mouse)
        };
        let used_by_messages = match self.messages.handle_mouse(mouse) {
            MouseResult::Ignored => false,
            MouseResult::Handled => true,
            MouseResult::Copy(text) => {
                self.copy(&text);
                true
            }
        };

        if !used_by_input && !used_by_messages {
            // Wheel scrolls 3 lines per notch. The wheel over the input box was already used by the input box;
            // over expanded tool content, scroll the content first, and the whole message area once it reaches the end
            let pos = Position::new(mouse.column, mouse.row);
            match mouse.kind {
                MouseEventKind::ScrollUp if !self.messages.scroll_detail(pos, -3) => {
                    self.messages.scroll_up_by(3)
                }
                MouseEventKind::ScrollDown if !self.messages.scroll_detail(pos, 3) => {
                    self.messages.scroll_down_by(3)
                }
                _ => {}
            }
        }

        self.update_pointer(Position::new(mouse.column, mouse.row))
    }

    /// Pick the pointer shape from the mouse position and drag state. Dragging wins, and holds even when the mouse leaves the area
    fn update_pointer(&mut self, pos: Position) -> io::Result<()> {
        // (over the panel, over a row that can be clicked) while the approval panel or the model picker is shown.
        // Approval wins if both were somehow up, as it does for drawing and keys
        let approval = self.running.as_ref().and_then(|r| r.approval.as_ref());
        let panel = match (approval, &self.picker) {
            (Some(approval), _) => Some((approval.prompt.contains(pos), false)),
            (None, Some(picker)) => Some((picker.contains(pos), picker.on_row(pos))),
            (None, None) => None,
        };
        let wanted = if let Some((over_panel, on_row)) = panel {
            // While a panel is shown the input box isn't on screen, so ignore its border; the panel gets the normal arrow,
            // except the picker's rows, which can be clicked
            if self.messages.is_dragging() {
                Pointer::Arrow
            } else if on_row {
                Pointer::Hand
            } else if over_panel || self.messages.on_scrollbar(pos) {
                Pointer::Arrow
            } else if self.messages.on_toggle(pos) {
                Pointer::Hand
            } else {
                Pointer::Text
            }
        } else if self.input.is_resizing() || self.input.on_top_border(pos) {
            Pointer::ResizeVertical
        } else if self.messages.is_dragging() || self.messages.on_scrollbar(pos) {
            Pointer::Arrow
        } else if self.messages.on_toggle(pos)
            || self.permission_badge.contains(pos)
            || self.model_label.contains(pos)
        {
            Pointer::Hand
        } else {
            Pointer::Text
        };
        // Every mouse move is an event; only send the escape sequence when the shape changes
        if wanted != self.pointer {
            wanted.apply()?;
            self.pointer = wanted;
        }
        Ok(())
    }

    /// Copy to the clipboard and show the result in a notification
    fn copy(&mut self, text: &str) {
        match self.clipboard.copy(text) {
            Ok(()) => self.toast.show(ToastKind::Success, "Copied"),
            Err(_) => self.toast.show(ToastKind::Error, "Copy failed"),
        }
    }

    /// Pasted text. If the whole thing is a few image file paths (files dragged into the terminal,
    /// copied in Finder), read them as image attachments; otherwise paste it into the input box as text
    fn on_paste(&mut self, text: String) {
        self.splash.skip();
        // While the model picker is open, pasted text goes into its filter
        if let Some(picker) = &mut self.picker {
            picker.paste(&text);
            return;
        }
        let paths = attachment::image_paths(&text);
        if paths.is_empty() {
            self.input.paste(&text);
            return;
        }
        for path in paths {
            match attachment::from_file(&path) {
                Ok(image) => self.attach(image),
                Err(e) => self.toast.show(ToastKind::Error, format!("{e:#}")),
            }
        }
    }

    /// Ctrl+V: check the clipboard for an image first and attach it if there is one; otherwise paste as text.
    /// The clipboard is a system resource; if we can't get it (e.g. over SSH), treat it as empty
    fn paste_clipboard(&mut self) {
        let Ok(image) = self.clipboard.image() else {
            if let Some(text) = self.clipboard.text() {
                self.on_paste(text);
            }
            return;
        };
        // arboard gives raw RGBA pixels while models want PNG / JPEG; attachment does the encoding
        match attachment::from_rgba(image.width as u32, image.height as u32, &image.bytes) {
            Ok(image) => self.attach(image),
            Err(e) => self.toast.show(ToastKind::Error, format!("{e:#}")),
        }
    }

    /// Attach an image to the input box, and say which number it is and how big
    fn attach(&mut self, image: Attachment) {
        let size = format!("{}×{}", image.width, image.height);
        let number = self.input.attach(image);
        self.toast
            .show(ToastKind::Success, format!("Added image {number} ({size})"));
    }

    /// Send a user message: record it in the history and request the model in the background
    fn send(&mut self, submission: Submission) {
        // The previous reply isn't back yet, so don't send: put the text and images back in the input box so nothing is lost
        if self.running.is_some() {
            self.input.restore(submission);
            self.toast
                .show(ToastKind::Error, "Wait until this reply finishes");
            return;
        }
        let Submission { text, images } = submission;
        // Local commands stay out of the conversation sent to the model.
        if images.is_empty() {
            let mut words = text.split_whitespace();
            if words.next() == Some("/model") {
                // Without a name: open the picker, and nothing goes into the conversation
                match words.next() {
                    None => self.open_picker(),
                    Some(name) => {
                        self.messages.push(Role::User, text.clone());
                        self.switch_model(name);
                    }
                }
                return;
            }
            if text.trim() == "/config" {
                self.messages.push(Role::User, text);
                self.messages
                    .push(Role::Assistant, self.registry.describe());
                return;
            }
            if text.trim() == "/md" {
                self.messages.push(Role::User, text);
                self.messages
                    .push(Role::Assistant, MARKDOWN_DEMO.to_string());
                return;
            }
        }

        // A switch can also leave images in the conversation sent on the next turn.
        if !self.model.vision && (!images.is_empty() || self.history.iter().any(|message| {
            matches!(message, Message::User(content) if content.iter().any(|part| matches!(part, UserContent::Image { .. })))
        })) {
            self.input.restore(Submission { text, images });
            self.toast.show(
                ToastKind::Error,
                format!(
                    "{} can't see images; use /model to switch to a model with vision",
                    self.model.id
                ),
            );
            return;
        }

        // The text shown on screen: images are replaced by a one-line label; the real images go into the history for the model
        self.messages.push(Role::User, shown_text(&text, &images));
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(UserContent::Text(text));
        }
        for image in &images {
            content.push(UserContent::Image {
                mime: image.mime.to_string(),
                data: image.data.clone(),
            });
        }
        self.history.push(Message::User(content));
        // The background task needs its own copy of the data ('static): clone the history and give it the Sender.
        // model is &'static, so it can just be passed in
        let (events_tx, events) = mpsc::channel();
        let system = self.prompt.render(self.model);
        let handle = self.runtime.spawn(agent::run_turn(
            self.model,
            system,
            self.history.clone(),
            events_tx,
        ));
        self.running = Some(RunningTurn::new(events, handle));
    }

    /// Open the model picker in place of the input box (/model, or a click on the model label).
    /// Refused while a reply is running, which also covers the approval panel: approval only happens during a reply
    fn open_picker(&mut self) {
        if self.running.is_some() {
            self.toast
                .show(ToastKind::Error, "Wait until this reply finishes");
            return;
        }
        let rows = self
            .registry
            .models
            .iter()
            .map(|model| PickerRow {
                provider: model.provider.clone(),
                id: model.id.clone(),
                effort: model.effort.map(String::from),
                vision: model.vision,
                key: key_status(model),
            })
            .collect();
        let current = self
            .registry
            .models
            .iter()
            .position(|model| std::ptr::eq(model, self.model))
            .unwrap_or(0);
        self.picker = Some(ModelPicker::new(rows, current));
    }

    /// The user is done with the picker: close it, and switch if they chose another model.
    /// No message goes into the conversation; the label and header show the new model, and a toast says so
    fn picked(&mut self, action: PickerAction) {
        self.picker = None;
        let PickerAction::Switch(index) = action else {
            return;
        };
        let model = &self.registry.models[index];
        if std::ptr::eq(model, self.model) {
            return;
        }
        self.model = model;
        // Say it now if there's no key, rather than when the first request fails
        let key = match key_status(model) {
            KeyStatus::Found => "",
            KeyStatus::AntLogin => " (no key: will try ant login)",
            KeyStatus::Missing => " (no key)",
        };
        self.toast.show(
            ToastKind::Success,
            format!("Switched to {}{key}", model.name()),
        );
    }

    /// /model provider/id: switch to that model and carry on with the same conversation
    fn switch_model(&mut self, name: &str) {
        let reply = if let Some(model) = self.registry.find(name) {
            self.model = model;
            format!("Switched to `{name}`")
        } else {
            format!("⚠ No model named `{name}`; type /model to choose one")
        };
        self.messages.push(Role::Assistant, reply);
    }

    /// Check whether the agent has sent anything. try_recv doesn't block: it returns right away if there's nothing.
    /// Display is left to TurnView; here we only store replies and tool results in the history. Returns true if anything arrived
    fn receive_events(&mut self) -> bool {
        let Some(running) = &mut self.running else {
            return false;
        };
        let mut received = false;
        let mut done = false;
        let full_access = self.permission == PermissionMode::FullAccess;
        while let Ok(event) = running.events.try_recv() {
            received = true;
            let messages = &mut self.messages;
            match event {
                AgentEvent::RequestStart => self.turn.request_start(),
                AgentEvent::Stream(event) => self.turn.stream(messages, event),
                AgentEvent::Reply(reply) => {
                    self.turn.reply(messages, &reply);
                    // The history keeps the full reply (including thinking); the next request must send it back unchanged
                    self.history.push(Message::Assistant(reply));
                }
                // Both grants skip the panel and show the call as running right away.
                AgentEvent::Approve { call, reply }
                    if full_access
                        || (running.allow_file_changes && approval::is_file_change(&call)) =>
                {
                    self.turn.answered(messages, &call.id, true);
                    let _ = reply.send(true);
                }
                AgentEvent::Approve { call, reply } => {
                    self.turn.ask_approval(messages, &call);
                    running.approval = Some(Approval {
                        prompt: ApprovalPrompt::new(&call),
                        call_id: call.id,
                        reply,
                    });
                }
                AgentEvent::ToolResult(result) => {
                    self.turn.tool_result(messages, &result);
                    self.history.push(Message::ToolResult(result));
                }
                AgentEvent::Error(e) => self.turn.error(messages, &e),
                AgentEvent::Done => done = true,
            }
        }
        if done {
            self.turn.done(&mut self.messages);
            self.running = None;
        }
        received
    }

    /// The agent is waiting for the user's approval
    fn is_asking(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|running| running.approval.is_some())
    }

    fn approval_mut(&mut self) -> Option<&mut Approval> {
        self.running.as_mut()?.approval.as_mut()
    }

    /// Switch the permission mode. If switching to full access while a question is open, treat it as the user clicking allow
    fn set_permission(&mut self, mode: PermissionMode) {
        self.permission = mode;
        let message = match mode {
            PermissionMode::AlwaysAsk => {
                // Explicitly switching back to asking should restore prompts for files too.
                if let Some(running) = &mut self.running {
                    running.allow_file_changes = false;
                }
                "always ask: you'll be asked before file changes and commands"
            }
            PermissionMode::FullAccess => {
                "full access: file changes and commands run without asking"
            }
        };
        self.toast.show(ToastKind::Success, message);
        if mode == PermissionMode::FullAccess && self.is_asking() {
            self.answer(Choice::Allow);
        }
    }

    /// The user made a choice: tell the agent and close the panel
    fn answer(&mut self, choice: Choice) {
        if choice == Choice::AllowAll {
            // When switching to full access, set_permission also answers the open question with "allow"
            self.set_permission(PermissionMode::FullAccess);
            return;
        }
        let allowed = choice.allowed();
        if let Some(running) = &mut self.running
            && let Some(approval) = running.approval.take()
        {
            if choice == Choice::AllowTurn {
                running.allow_file_changes = true;
            }
            self.turn
                .answered(&mut self.messages, &approval.call_id, allowed);
            // If the agent is already gone (e.g. it ended with an error), sending fails; ignore it
            let _ = approval.reply.send(allowed);
        }
    }

    /// Cancel the running turn
    fn cancel(&mut self) {
        let Some(running) = self.running.take() else {
            return;
        };
        // abort makes the background task stop at its next await. Everything it holds gets dropped:
        // the network reply being read, a running bash process (kill_on_drop)
        running.handle.abort();
        for call_id in self.turn.cancel(&mut self.messages) {
            self.history.push(Message::ToolResult(ToolResult {
                call_id,
                content: "Cancelled by the user".to_string(),
                is_error: true,
            }));
        }
    }

    // &mut self: the message area fixes its own scroll position while drawing
    fn render(&mut self, frame: &mut Frame) {
        // At the bottom is the input box, the approval panel while waiting for approval, or the model picker. The height follows the content, but the message area keeps at least 3 rows
        let screen = frame.area();
        let max_height = screen.height.saturating_sub(3);
        let bottom_height = match (
            self.running.as_ref().and_then(|r| r.approval.as_ref()),
            &self.picker,
        ) {
            (Some(approval), _) => approval.prompt.height().min(max_height),
            // The picker always keeps its title, one row and its keys, even if the message area gets less than 3 rows
            (None, Some(picker)) => picker.height().min(max_height).max(3).min(screen.height),
            (None, None) => self.input.height(screen.width, max_height),
        };
        let [messages_area, bottom_area] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(bottom_height)])
                .areas(screen);
        // Too short to show the whole header above the input box: don't animate a picture that can't be seen,
        // show the finished header straight away and let the message area show what fits
        if self.splash.is_playing() && messages_area.height < header::height(messages_area.width) {
            self.splash.skip();
            self.update_header();
        }

        frame.render_widget(&mut self.messages, messages_area);
        // While the approval panel is up the permission badge isn't on screen; clear its area so an invisible badge can't be hovered or clicked
        // The same goes for the model label, and for the model picker
        if self.is_asking() || self.picker.is_some() {
            self.permission_badge.hide();
            self.model_label.hide();
        }
        if let Some(approval) = self.approval_mut() {
            // No cursor during approval: typing doesn't go into the input box then
            frame.render_widget(&mut approval.prompt, bottom_area);
        } else if let Some(picker) = &mut self.picker {
            // No cursor in the picker either: typing goes into its filter
            frame.render_widget(picker, bottom_area);
        } else {
            frame.render_widget(&mut self.input, bottom_area);
            // The permission mode goes on the input box's bottom border, right-aligned, 2 cells in from each side to stay clear of the rounded corners
            let border = Rect::new(
                bottom_area.x + 2,
                bottom_area.bottom().saturating_sub(1),
                bottom_area.width.saturating_sub(4),
                1,
            );
            let allow_file_changes = self.running.as_ref().is_some_and(|r| r.allow_file_changes);
            self.permission_badge.render(
                self.permission,
                allow_file_changes,
                border,
                frame.buffer_mut(),
            );
            // The model goes on the same border, left-aligned, in whatever room the badge leaves
            let model = ModelName {
                provider: &self.model.provider,
                id: &self.model.id,
                effort: self.model.effort,
            };
            self.model_label.render(
                &model,
                border,
                self.permission_badge.area(),
                frame.buffer_mut(),
            );
            // Waiting for a reply or thinking: "thinking" and the seconds on the left of the input box's top border
            self.drawn_thinking = self.turn.thinking_seconds();
            if let Some(seconds) = self.drawn_thinking {
                let title = Rect::new(
                    bottom_area.x + 2,
                    bottom_area.y,
                    bottom_area.width.saturating_sub(4),
                    1,
                );
                frame.render_widget(thinking_title(seconds), title);
            }
            // While hovering the badge, show a tooltip above the input box (with the shortcut), over the message area
            self.permission_badge
                .render_tooltip(screen, bottom_area.y, frame.buffer_mut());
            // The real cursor can only be set through Frame: the input box computes the position, and it's placed here
            if let Some(pos) = self.input.cursor_position(bottom_area) {
                frame.set_cursor_position(pos);
            }
        }
        // Notifications are drawn last, on top of everything
        frame.render_widget(&self.toast, screen);
    }
}

/// Draw a frame wrapped in "synchronized update" markers (ESC [ ? 2026 h / l).
/// After the start marker the terminal holds off refreshing the screen until the end marker, then shows the whole frame at once.
/// Without it the terminal may refresh halfway through a frame, with the cursor still where the message area was being written, so it jumps and flickers.
/// Terminals that don't support it ignore both sequences
fn draw(terminal: &mut DefaultTerminal, render: impl FnOnce(&mut Frame)) -> io::Result<()> {
    execute!(io::stdout(), BeginSynchronizedUpdate)?;
    let result = terminal.draw(render).map(|_| ());
    execute!(io::stdout(), EndSynchronizedUpdate)?;
    result
}

/// Whether a model has a key, as the picker and its toast show it. key_source looks at the config and env vars only;
/// whether ant login works isn't known until a request tries it
fn key_status(model: &Model) -> KeyStatus {
    match model.key_source() {
        Some(_) => KeyStatus::Found,
        None if model.can_use_ant() => KeyStatus::AntLogin,
        None => KeyStatus::Missing,
    }
}

/// The markdown rendering demo, shown when you send /md
const MARKDOWN_DEMO: &str = include_str!("ui/demo.md");

/// "✻ thinking 3s · esc to cancel" above the input box
fn thinking_title(seconds: u64) -> Line<'static> {
    Line::from(vec![
        Span::styled(" ✻ ", Style::new().fg(ACCENT)),
        Span::styled("thinking", Style::new().fg(ACCENT).italic()),
        Span::styled(
            format!(" {seconds}s · esc to cancel "),
            Style::new().fg(MUTED),
        ),
    ])
}

/// The text of a user message shown on screen: the original text followed by a label per image
fn shown_text(text: &str, images: &[Attachment]) -> String {
    let mut shown = text.to_string();
    for image in images {
        if !shown.is_empty() {
            shown.push(' ');
        }
        shown.push_str(&image.label());
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    /// Drive the UI through the agent's channel without making model requests or running tools.
    fn start_turn(app: &mut App) -> mpsc::Sender<AgentEvent> {
        assert!(app.running.is_none());
        let (tx, events) = mpsc::channel();
        app.running = Some(RunningTurn::new(events, app.runtime.spawn(async {})));
        tx
    }

    fn ask(app: &mut App, tx: &mpsc::Sender<AgentEvent>, name: &str) -> oneshot::Receiver<bool> {
        let call = llm::ToolCall {
            id: name.into(),
            name: name.into(),
            arguments: serde_json::json!({}),
        };
        let (reply, answer) = oneshot::channel();
        tx.send(AgentEvent::Approve { call, reply }).unwrap();
        assert!(app.receive_events());
        answer
    }

    fn badge_row(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let frame = terminal.draw(|frame| app.render(frame)).unwrap();
        (0..80).map(|x| frame.buffer[(x, 23)].symbol()).collect()
    }

    #[test]
    fn turn_approval_only_covers_file_changes() {
        let mut app = App::new().unwrap();
        let tx = start_turn(&mut app);
        let mut first = ask(&mut app, &tx, "edit_file");
        assert!(app.is_asking());
        app.on_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        assert!(first.try_recv().unwrap());
        assert_eq!(app.permission, PermissionMode::AlwaysAsk);
        assert!(badge_row(&mut app).contains("file changes allowed this turn"));

        tx.send(AgentEvent::RequestStart).unwrap();
        for name in ["write_file", "edit_file"] {
            assert!(ask(&mut app, &tx, name).try_recv().unwrap());
            assert!(!app.is_asking());
        }
        let mut command = ask(&mut app, &tx, "bash");
        app.on_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        assert!(app.is_asking());
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!command.try_recv().unwrap());

        tx.send(AgentEvent::Done).unwrap();
        app.receive_events();
        assert!(badge_row(&mut app).contains("always ask"));
        let tx = start_turn(&mut app);
        let _answer = ask(&mut app, &tx, "write_file");
        assert!(app.is_asking());
    }

    #[test]
    fn switching_back_to_always_ask_restores_file_prompts() {
        let mut app = App::new().unwrap();
        let tx = start_turn(&mut app);
        let mut file = ask(&mut app, &tx, "write_file");
        app.answer(Choice::AllowTurn);
        assert!(file.try_recv().unwrap());
        let mut command = ask(&mut app, &tx, "bash");
        app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert!(command.try_recv().unwrap());
        assert!(badge_row(&mut app).contains("full access"));
        assert!(ask(&mut app, &tx, "bash").try_recv().unwrap());

        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.permission, PermissionMode::AlwaysAsk);
        let _answer = ask(&mut app, &tx, "edit_file");
        assert!(app.is_asking());
    }

    #[test]
    fn errors_and_cancellation_drop_turn_approval() {
        let mut app = App::new().unwrap();
        for cancel in [false, true] {
            let tx = start_turn(&mut app);
            let mut first = ask(&mut app, &tx, "write_file");
            assert!(app.is_asking());
            app.on_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
            assert!(first.try_recv().unwrap());
            if cancel {
                app.cancel();
            } else {
                tx.send(AgentEvent::Error("failed".into())).unwrap();
                tx.send(AgentEvent::Done).unwrap();
                app.receive_events();
            }
            assert!(app.running.is_none());
            assert_eq!(app.permission, PermissionMode::AlwaysAsk);
        }
    }

    /// The whole screen as text, one string per row
    fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let frame = terminal.draw(|frame| app.render(frame)).unwrap();
        (0..height)
            .map(|y| (0..width).map(|x| frame.buffer[(x, y)].symbol()).collect())
            .collect()
    }

    fn key(app: &mut App, code: KeyCode) {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        // The event loop brings the header up to date at the top of every round
        app.update_header();
    }

    #[test]
    fn header_is_at_the_top_without_a_splash_in_tests() {
        let mut app = App::new().unwrap();
        assert!(!app.splash.is_playing());
        let rows = screen(&mut app, 80, 24);
        assert!(rows[1].contains("╭─╮         capy  v0.1.0"), "{rows:#?}");
        assert!(rows[2].contains("deepseek-flash"));
        assert!(rows[5].contains("↑↓ history  ⇧Tab permission mode  /model switch model"));
        // The header spans the full width, like the mockup: the drawing starts at column 3
        assert!(rows[3].starts_with("   ╭──────╯"));
    }

    #[test]
    fn a_key_skips_the_splash_and_still_counts() {
        let mut app = App::new().unwrap();
        app.splash = Splash::new(true);
        app.update_header();
        assert!(app.splash.is_playing());
        // Frame 0: only the start of the waterline, no name yet
        let rows = screen(&mut app, 80, 24);
        assert!(!rows.iter().any(|row| row.contains("capy")));

        key(&mut app, KeyCode::Char('/'));
        assert!(!app.splash.is_playing());
        let rows = screen(&mut app, 80, 24);
        assert!(rows[1].contains("capy  v0.1.0"));
        // The key that skipped it is in the input box
        assert!(rows.iter().any(|row| row.starts_with("│ / ")), "{rows:#?}");

        // The rest of the typing works as usual, and Enter sends
        for c in "model".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        key(&mut app, KeyCode::Enter);
        let rows = screen(&mut app, 80, 40);
        assert!(
            rows.iter().any(|row| row.contains("Switch model")),
            "{rows:#?}"
        );
    }

    #[test]
    fn a_mouse_event_skips_the_splash() {
        let mut app = App::new().unwrap();
        app.splash = Splash::new(true);
        app.update_header();
        let moved = MouseEvent {
            kind: MouseEventKind::Moved,
            column: 10,
            row: 10,
            modifiers: KeyModifiers::NONE,
        };
        app.on_mouse(moved).unwrap();
        assert!(!app.splash.is_playing());
    }

    #[test]
    fn short_terminal_skips_the_splash() {
        let mut app = App::new().unwrap();
        app.splash = Splash::new(true);
        app.update_header();
        // 9 rows: the input box takes 5, leaving 4 for a 6-row header
        screen(&mut app, 80, 9);
        assert!(!app.splash.is_playing());
        // Tall enough: it keeps playing
        let mut app = App::new().unwrap();
        app.splash = Splash::new(true);
        app.update_header();
        screen(&mut app, 80, 24);
        assert!(app.splash.is_playing());
    }

    #[test]
    fn config_and_model_commands_are_local_and_session_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let config = r#"
            model = "custom/extra/model"
            [[models]]
            provider = "custom"
            id = "extra/model"
            api = "anthropic"
            base_url = "https://custom.example"
            api_key_env = "CAPY_TEST_UNSET_E9366AFD1E41"
            vision = true
        "#;
        std::fs::write(&path, config).unwrap();
        let registry = Box::leak(Box::new(llm::Registry::load(Some(&path))));
        let mut app = App::with_registry(registry).unwrap();
        assert_eq!(app.model.name(), "custom/extra/model");
        send(&mut app, "/model");
        let text = screen(&mut app, 140, 50).join("\n");
        assert!(text.contains("› ● custom     extra/model"), "{text}");
        assert!(
            text.contains("extra/model                vision  no key"),
            "{text}"
        );
        key(&mut app, KeyCode::Esc);
        for command in ["/model anthropic/claude-haiku-5-5", "/config"] {
            send(&mut app, command);
        }
        let text = screen(&mut app, 140, 50).join("\n");
        assert!(text.contains("Startup model custom/extra/model"), "{text}");
        assert!(text.contains("https://custom.example"));
        assert_eq!(app.model.id, "claude-haiku-5-5");
        assert!(app.history.is_empty() && app.running.is_none());
        assert_eq!(std::fs::read_to_string(path).unwrap(), config);
    }

    #[test]
    fn text_only_model_does_not_receive_images_from_history() {
        let mut app = App::new().unwrap();
        app.history.push(Message::User(vec![UserContent::Image {
            mime: "image/png".into(),
            data: "AA".into(),
        }]));
        app.switch_model("deepseek/deepseek-v4-pro");
        app.send(Submission {
            text: "follow up".into(),
            images: vec![],
        });
        assert!(app.running.is_none());
        assert_eq!(app.history.len(), 1);
        app.send(Submission {
            text: "/model anthropic/claude-opus-5-5".into(),
            images: vec![],
        });
        assert!(app.model.vision);
    }

    #[test]
    fn startup_warning_stays_out_of_model_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "model = false").unwrap();
        let registry = Box::leak(Box::new(llm::Registry::load(Some(&path))));
        let mut app = App::with_registry(registry).unwrap();
        assert_eq!(app.model.name(), llm::DEFAULT_MODEL);
        let text = screen(&mut app, 140, 30).join("\n");
        assert_eq!(text.matches("config.toml").count(), 1);
        assert!(text.contains("line 1"));
        assert!(app.history.is_empty());
    }

    #[test]
    fn header_follows_the_model() {
        let mut app = App::new().unwrap();
        let start = app.model.id.as_str();
        assert!(screen(&mut app, 80, 24)[2].contains(start));
        let other = app.registry.models.iter().find(|m| m.id != start).unwrap();
        app.switch_model(&format!("{}/{}", other.provider, other.id));
        app.update_header();
        let rows = screen(&mut app, 80, 24);
        assert!(rows[2].contains(&other.id), "{rows:#?}");
        assert!(!rows[2].contains(start));
    }

    /// The bottom row (the input box's bottom border) at this width, 24 rows high
    fn bottom_row(app: &mut App, width: u16) -> String {
        screen(app, width, 24).pop().unwrap()
    }

    fn use_model(app: &mut App, name: &str) {
        app.switch_model(name);
        assert_eq!(format!("{}/{}", app.model.provider, app.model.id), name);
    }

    #[test]
    fn model_label_sits_bottom_left() {
        let mut app = App::new().unwrap();
        let row = bottom_row(&mut app, 80);
        assert!(row.starts_with("╰─ deepseek/deepseek-flash ─"), "{row}");
        // The badge keeps its place on the right
        assert!(row.ends_with("─ always ask ─╯"), "{row}");
    }

    #[test]
    fn model_label_follows_a_switch() {
        let mut app = App::new().unwrap();
        bottom_row(&mut app, 80);
        use_model(&mut app, "anthropic/claude-opus-5-5");
        let row = bottom_row(&mut app, 80);
        assert!(
            row.starts_with("╰─ anthropic/claude-opus-5-5 · high ─"),
            "{row}"
        );
        assert!(!row.contains("deepseek"));
    }

    #[test]
    fn model_label_shortens_then_hides_and_never_meets_the_badge() {
        let mut app = App::new().unwrap();
        use_model(&mut app, "anthropic/claude-opus-5-5");
        assert!(bottom_row(&mut app, 50).starts_with("╰─ claude-opus-5-5 · high ─"));
        assert!(bottom_row(&mut app, 34).starts_with("╰─ claude-opus-5-5 ─"));
        assert!(bottom_row(&mut app, 30).starts_with("╰─ claude-opu… ─"));
        assert!(bottom_row(&mut app, 24).starts_with("╰─ clau… ─ always ask ─╯"));
        // No room left of the badge for 4 characters and the ellipsis: just the border
        assert_eq!(bottom_row(&mut app, 23), "╰──────── always ask ─╯");
        for width in 4..=80 {
            let row = bottom_row(&mut app, width);
            let cells: Vec<char> = row.chars().collect();
            assert_eq!(cells[0], '╰', "{width}: {row}");
            assert_eq!(cells[cells.len() - 1], '╯', "{width}: {row}");
            // The badge, when it fits, is always whole; the label always ends at least one border cell before it
            // 2 corner cells on each side + " always ask "
            if width >= 16 {
                assert!(row.ends_with("─ always ask ─╯"), "{width}: {row}");
                let badge = row.find(" always ask ").unwrap();
                if let Some(end) = row.find("5 ").or_else(|| row.find("… ")) {
                    assert!(end + 2 < badge, "{width}: {row}");
                }
            }
            // Shortened, but never more than 4 characters and an ellipsis
            assert!(
                !row.contains("cla… ") && !row.contains("cl… "),
                "{width}: {row}"
            );
        }
        // The long badge wins too
        let tx = start_turn(&mut app);
        let _answer = ask(&mut app, &tx, "edit_file");
        app.answer(Choice::AllowTurn);
        let row = bottom_row(&mut app, 50);
        assert!(row.starts_with("╰─ claude-opu… ─ file changes"), "{row}");
    }

    #[test]
    fn model_label_hides_during_approval() {
        let mut app = App::new().unwrap();
        bottom_row(&mut app, 80);
        let tx = start_turn(&mut app);
        let _answer = ask(&mut app, &tx, "bash");
        let row = bottom_row(&mut app, 80);
        assert!(!row.contains("deepseek"), "{row}");
        // Gone for the mouse too: no hand pointer, no click
        assert!(!app.model_label.contains(Position::new(5, 23)));
    }

    fn send(app: &mut App, text: &str) {
        app.send(Submission {
            text: text.into(),
            images: vec![],
        });
        app.update_header();
    }

    fn mouse(app: &mut App, kind: MouseEventKind, column: u16, row: u16) {
        let event = MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        app.on_mouse(event).unwrap();
        app.update_header();
    }

    fn click(app: &mut App, column: u16, row: u16) {
        mouse(
            app,
            MouseEventKind::Down(event::MouseButton::Left),
            column,
            row,
        );
        mouse(
            app,
            MouseEventKind::Up(event::MouseButton::Left),
            column,
            row,
        );
    }

    /// Type /model and press Enter, as the user does
    fn open_with_keys(app: &mut App) {
        for c in "/model".chars() {
            key(app, KeyCode::Char(c));
        }
        key(app, KeyCode::Enter);
    }

    /// The row of the screen that contains text
    fn row_of(rows: &[String], text: &str) -> u16 {
        rows.iter().position(|row| row.contains(text)).unwrap() as u16
    }

    #[test]
    fn slash_model_opens_the_picker_on_the_current_model() {
        let mut app = App::new().unwrap();
        open_with_keys(&mut app);
        assert!(app.picker.is_some());
        let rows = screen(&mut app, 80, 24);
        // 6 models: 2 border rows + 6, at the bottom in place of the input box
        assert!(rows[16].starts_with("╭ Switch model ─"), "{rows:#?}");
        assert!(
            rows[17].starts_with("│ › ● deepseek   deepseek-flash"),
            "{rows:#?}"
        );
        assert!(rows[23].contains("↑↓ choose · Enter switch · Esc cancel · type to filter"));
        // Neither the label nor the badge is on screen, nor reachable by the mouse
        assert!(!rows[23].contains("always ask"));
        assert!(!app.model_label.contains(Position::new(5, 23)));
        // Nothing went into the conversation: no list, no "/model" message
        assert!(!rows.iter().any(|row| row.contains("Available models")));
        assert!(
            !rows[..16]
                .iter()
                .any(|row| row.starts_with("> /model") || row.contains("│ /model"))
        );
        assert!(app.history.is_empty() && app.running.is_none());
    }

    #[test]
    fn picker_keys_wrap_and_enter_switches_quietly() {
        let mut app = App::new().unwrap();
        let before = screen(&mut app, 80, 24);
        open_with_keys(&mut app);
        // Up from the first model wraps to the last one
        key(&mut app, KeyCode::Up);
        let rows = screen(&mut app, 80, 24);
        assert!(
            rows[22].contains("› ") && rows[22].contains("claude-haiku-5-5"),
            "{rows:#?}"
        );
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Enter);
        assert!(app.picker.is_none());
        assert_eq!(app.model.name(), "anthropic/claude-haiku-5-5");
        let toast = app.toast.text().unwrap();
        assert!(
            toast.starts_with("Switched to anthropic/claude-haiku-5-5"),
            "{toast}"
        );
        let rows = screen(&mut app, 80, 24);
        // The label and the header show the new model; the input box is back
        assert!(
            rows[23].starts_with("╰─ anthropic/claude-haiku-5-5 · medium ─"),
            "{rows:#?}"
        );
        assert!(rows[2].contains("claude-haiku-5-5"), "{rows:#?}");
        // and nothing was added to the conversation: below the header, the message area looks as it did
        assert_eq!(rows[6..19], before[6..19]);
        // Focus is back in the input box
        key(&mut app, KeyCode::Char('x'));
        assert!(screen(&mut app, 80, 24)[20].starts_with("│ x"));
    }

    #[test]
    fn esc_or_the_current_model_changes_nothing() {
        let mut app = App::new().unwrap();
        open_with_keys(&mut app);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Esc);
        assert!(app.picker.is_none());
        assert_eq!(app.model.name(), "deepseek/deepseek-flash");
        assert!(app.toast.text().is_none());
        // Enter on the current model just closes it
        open_with_keys(&mut app);
        key(&mut app, KeyCode::Enter);
        assert!(app.picker.is_none());
        assert!(app.toast.text().is_none());
    }

    #[test]
    fn the_picker_filters_and_handles_no_match() {
        let mut app = App::new().unwrap();
        open_with_keys(&mut app);
        for c in "OPUS".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        let rows = screen(&mut app, 80, 24);
        assert!(rows[16].contains("filter OPUS"), "{rows:#?}");
        assert!(
            rows[17].contains("› ") && rows[17].contains("anthropic  claude-opus-5-5"),
            "{rows:#?}"
        );
        assert!(!rows[18].contains("claude"));
        for c in "zz".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        let rows = screen(&mut app, 80, 24);
        assert!(rows[17].contains("no matching model"), "{rows:#?}");
        // Enter does nothing: still open, same model
        key(&mut app, KeyCode::Enter);
        assert!(app.picker.is_some());
        assert_eq!(app.model.name(), "deepseek/deepseek-flash");
        key(&mut app, KeyCode::Backspace);
        key(&mut app, KeyCode::Backspace);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.model.name(), "anthropic/claude-opus-5-5");
    }

    #[test]
    fn clicking_a_picker_row_switches_and_shows_the_hand() {
        let mut app = App::new().unwrap();
        open_with_keys(&mut app);
        let rows = screen(&mut app, 80, 24);
        let sonnet = row_of(&rows, "claude-sonnet-5-5");
        mouse(&mut app, MouseEventKind::Moved, 20, sonnet);
        assert_eq!(app.pointer, Pointer::Hand);
        // Hovering moves the highlight there
        let rows = screen(&mut app, 80, 24);
        assert!(rows[sonnet as usize].contains("› "), "{rows:#?}");
        // The panel's border gets the arrow
        mouse(&mut app, MouseEventKind::Moved, 20, 16);
        assert_eq!(app.pointer, Pointer::Arrow);
        click(&mut app, 20, sonnet);
        assert!(app.picker.is_none());
        assert_eq!(app.model.name(), "anthropic/claude-sonnet-5-5");
    }

    #[test]
    fn the_picker_wont_open_during_a_reply_or_approval() {
        let mut app = App::new().unwrap();
        bottom_row(&mut app, 80);
        let tx = start_turn(&mut app);
        open_with_keys(&mut app);
        assert!(app.picker.is_none());
        assert_eq!(app.toast.text(), Some("Wait until this reply finishes"));
        // The typed /model is back in the input box, as with any refused send
        assert!(screen(&mut app, 80, 24)[20].starts_with("│ /model"));
        // The label click is refused the same way
        app.toast = Toast::default();
        click(&mut app, 5, 23);
        assert!(app.picker.is_none());
        assert_eq!(app.toast.text(), Some("Wait until this reply finishes"));
        // During approval the label is gone and opening is refused; approval keeps the bottom
        let _answer = ask(&mut app, &tx, "bash");
        app.open_picker();
        assert!(app.picker.is_none());
        let rows = screen(&mut app, 80, 24);
        assert!(
            rows.iter().any(|row| row.contains("Approval needed")),
            "{rows:#?}"
        );
    }

    #[test]
    fn clicking_the_model_label_opens_the_picker() {
        let mut app = App::new().unwrap();
        bottom_row(&mut app, 80);
        assert!(app.model_label.contains(Position::new(5, 23)));
        mouse(&mut app, MouseEventKind::Moved, 5, 23);
        assert_eq!(app.pointer, Pointer::Hand);
        click(&mut app, 5, 23);
        assert!(app.picker.is_some());
        let rows = screen(&mut app, 80, 24);
        assert!(rows[16].starts_with("╭ Switch model ─"), "{rows:#?}");
        // The release that opened it didn't also pick the row now under the mouse
        assert!(app.picker.is_some());
        assert_eq!(app.model.name(), "deepseek/deepseek-flash");
    }

    #[test]
    fn a_short_terminal_still_shows_the_title_a_row_and_the_keys() {
        for height in [3, 5, 8] {
            let mut app = App::new().unwrap();
            open_with_keys(&mut app);
            let rows = screen(&mut app, 80, height);
            let title = row_of(&rows, "Switch model") as usize;
            assert!(
                rows[title + 1].contains("› ● deepseek"),
                "{height}: {rows:#?}"
            );
            assert!(
                rows[height as usize - 1].contains("Enter switch"),
                "{height}: {rows:#?}"
            );
            // The panel gets what's left above the message area's 3 rows, but never less than 3 rows itself
            assert_eq!(
                title,
                height as usize - (height as usize - 3).max(3),
                "{height}: {rows:#?}"
            );
            // Moving the cursor keeps it in view, even with a single row
            key(&mut app, KeyCode::Down);
            let rows = screen(&mut app, 80, height);
            assert!(
                rows.iter()
                    .any(|row| row.contains("› ") && row.contains("deepseek-v4-pro")),
                "{height}: {rows:#?}"
            );
        }
    }

    #[test]
    fn slash_model_with_a_name_still_switches_directly() {
        let mut app = App::new().unwrap();
        send(&mut app, "/model anthropic/claude-opus-5-5");
        assert!(app.picker.is_none());
        assert_eq!(app.model.name(), "anthropic/claude-opus-5-5");
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(
            text.contains("Switched to anthropic/claude-opus-5-5"),
            "{text}"
        );
        send(&mut app, "/model nope/nope");
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains("type /model to choose one"), "{text}");
    }
}
